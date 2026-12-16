//! Explicit injected pointer admission; no compositor/global input source.
use crate::{
    CefDocumentState, CefFrameIdentity, CefInstanceId, CefViewId, DocumentRevision, WebError,
};
use std::io::{ErrorKind, Write};

/// Once-Ready view/document target, independent of effective property revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CefPointerTarget {
    instance: CefInstanceId,
    wire: Target,
}
impl CefPointerTarget {
    pub(crate) fn from_frame(frame: CefFrameIdentity) -> Self {
        Self {
            instance: frame.instance(),
            wire: Target {
                epoch: frame.transport_epoch(),
                generation: frame.viewport_generation(),
                document: frame.document_revision().get(),
            },
        }
    }
    /// Browser instance, retained across helper recreation.
    pub fn instance(self) -> CefInstanceId {
        self.instance
    }
    /// Native helper epoch; old input is never replayed after recovery.
    pub fn transport_epoch(self) -> u64 {
        self.wire.epoch
    }
    /// Requested viewport generation associated with the logical coordinates.
    pub fn viewport_generation(self) -> u64 {
        self.wire.generation
    }
    /// Last-observed main document association, not an instantaneous remote fence.
    pub fn document_revision(self) -> DocumentRevision {
        DocumentRevision::observed(self.wire.document)
    }
}
/// Integer view-local logical DIP, never physical/global coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CefPointerEvent {
    Move {
        x: i32,
        y: i32,
    },
    LeftDown {
        x: i32,
        y: i32,
    },
    LeftUp {
        x: i32,
        y: i32,
    },
    /// Uses the last admitted in-view position; pressed capture is cancelled.
    Leave,
}
/// Host admission only, never a native/DOM/paint acknowledgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CefPointerAdmission {
    Queued {
        ordinal: u64,
        coalesced: bool,
    },
    /// No ordinal, queue or edge-state mutation; caller may retry or cancel.
    Backpressured,
    /// An outside Move/Up while pressed became explicit capture cancellation.
    Cancelled {
        ordinal: u64,
    },
}
/// `WLPT`: signature, view, version, target, ordinal, kind, position, buttons, zeros.
pub(crate) const BYTES: usize = 68;
pub(crate) const TURN: usize = 8;
const CAPACITY: usize = 32;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub epoch: u64,
    pub generation: u64,
    pub document: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub target: Target,
    pub ordinal: u64,
    pub kind: u32,
    pub x: i32,
    pub y: i32,
    pub buttons: u32,
}
impl Record {
    pub fn encode(self, view: CefViewId) -> [u8; BYTES] {
        let mut bytes = [0; BYTES];
        bytes[..4].copy_from_slice(b"WLPT");
        crate::cef_ipc::put_view(&mut bytes, view);
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        for (at, value) in [
            (12, self.target.epoch),
            (20, self.target.generation),
            (28, self.target.document),
            (36, self.ordinal),
        ] {
            bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        for (at, value) in [
            (44, self.kind),
            (48, self.x as u32),
            (52, self.y as u32),
            (56, self.buttons),
        ] {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }
    /// Decodes a record already routed to its view by its address.
    pub fn decode(bytes: &[u8]) -> Result<Self, WebError> {
        if bytes.len() != BYTES
            || &bytes[..4] != b"WLPT"
            || bytes[8..12] != 2u32.to_le_bytes()
            || bytes[60..] != [0; 8]
        {
            return Err(WebError::Limit("invalid pointer envelope"));
        }
        let u64_at = |i| u64::from_le_bytes(bytes[i..i + 8].try_into().expect("fixed pointer u64"));
        let u32_at = |i| u32::from_le_bytes(bytes[i..i + 4].try_into().expect("fixed pointer u32"));
        let result = Self {
            target: Target {
                epoch: u64_at(12),
                generation: u64_at(20),
                document: u64_at(28),
            },
            ordinal: u64_at(36),
            kind: u32_at(44),
            x: u32_at(48) as i32,
            y: u32_at(52) as i32,
            buttons: u32_at(56),
        };
        if result.target.document == 0
            || result.target.generation == 0
            || result.target.epoch != result.target.generation >> 32
            || result.ordinal == 0
            || result.kind > 4
            || result.buttons > 1
            || (matches!(result.kind, 2..=4) && result.buttons != 0)
            || (result.kind == 1 && result.buttons != 1)
        {
            return Err(WebError::Limit("invalid pointer fields"));
        }
        Ok(result)
    }
}
#[derive(Debug)]
pub(crate) struct Queue {
    slots: [Option<Record>; CAPACITY],
    head: usize,
    len: usize,
    ordinal: u64,
    projection: Option<CefPointerTarget>,
    ready: Option<CefPointerTarget>,
    inside: bool,
    down: bool,
    position: [i32; 2],
}
impl Default for Queue {
    fn default() -> Self {
        Self {
            slots: [None; CAPACITY],
            head: 0,
            len: 0,
            ordinal: 0,
            projection: None,
            ready: None,
            inside: false,
            down: false,
            position: [0; 2],
        }
    }
}
impl Queue {
    pub fn ordinal(&self) -> u64 {
        self.ordinal
    }
    pub fn restore_ordinal(&mut self, ordinal: u64) {
        self.ordinal = ordinal;
    }
    pub fn target(&self) -> Option<CefPointerTarget> {
        self.ready
    }
    pub fn pending(&self) -> bool {
        self.len != 0
    }
    fn clear(&mut self) {
        self.slots.fill(None);
        self.head = 0;
        self.len = 0;
    }
    fn push(&mut self, record: Record) {
        self.slots[(self.head + self.len) % CAPACITY] = Some(record);
        self.len += 1;
    }
    fn next(&self) -> Result<u64, WebError> {
        self.ordinal
            .checked_add(1)
            .ok_or(WebError::Limit("pointer ordinal exhausted"))
    }
    pub fn observe(&mut self, state: CefDocumentState) -> Result<(), WebError> {
        let identity = state.identity();
        let projection = (identity.document_revision().get() != 0)
            .then(|| CefPointerTarget::from_frame(identity));
        if self.projection != projection {
            self.cancel()?;
            self.projection = projection;
            self.ready = None;
        }
        if matches!(state, CefDocumentState::Ready { .. }) {
            self.ready = projection;
        }
        Ok(())
    }
    /// Clear ordinary entries first: cancellation never waits for an empty slot.
    pub fn cancel(&mut self) -> Result<Option<u64>, WebError> {
        let Some(target) = self.projection else {
            self.clear();
            self.inside = false;
            self.down = false;
            return Ok(None);
        };
        let ordinal = self.next()?;
        self.clear();
        self.push(Record {
            target: target.wire,
            ordinal,
            kind: 4,
            x: self.position[0],
            y: self.position[1],
            buttons: 0,
        });
        self.ordinal = ordinal;
        self.inside = false;
        self.down = false;
        Ok(Some(ordinal))
    }
    pub fn stop(&mut self) {
        self.clear();
        self.ready = None;
        self.projection = None;
        self.inside = false;
        self.down = false;
    }
    pub fn inject(
        &mut self,
        target: CefPointerTarget,
        event: CefPointerEvent,
        extent: [u32; 2],
    ) -> Result<CefPointerAdmission, WebError> {
        if self.ready != Some(target) || self.projection != Some(target) {
            return Err(WebError::Limit("stale or unready pointer target"));
        }
        let (kind, x, y) = match event {
            CefPointerEvent::Move { x, y } => (0, x, y),
            CefPointerEvent::LeftDown { x, y } => (1, x, y),
            CefPointerEvent::LeftUp { x, y } => (2, x, y),
            CefPointerEvent::Leave => (3, self.position[0], self.position[1]),
        };
        if kind != 3 && (x < 0 || y < 0 || x as u32 >= extent[0] || y as u32 >= extent[1]) {
            if self.inside && matches!(kind, 0 | 2) {
                return Ok(CefPointerAdmission::Cancelled {
                    ordinal: self.cancel()?.expect("admitted target"),
                });
            }
            return Err(WebError::Limit(
                "pointer coordinates outside requested CSS view",
            ));
        }
        if (kind == 1 && (!self.inside || self.down))
            || (kind == 2 && (!self.inside || !self.down))
            || (kind == 3 && !self.inside)
        {
            return Err(WebError::Limit("invalid pointer edge transition"));
        }
        let buttons = match kind {
            1 => 1,
            2 | 3 => 0,
            _ => u32::from(self.down),
        };
        let coalesced = kind == 0
            && self.len > 0
            && self.slots[(self.head + self.len - 1) % CAPACITY].is_some_and(|last| {
                last.kind == 0 && last.target == target.wire && last.buttons == buttons
            });
        if self.len == CAPACITY && !coalesced {
            return Ok(CefPointerAdmission::Backpressured);
        }
        let ordinal = self.next()?;
        let record = Record {
            target: target.wire,
            ordinal,
            kind,
            x,
            y,
            buttons,
        };
        if coalesced {
            self.slots[(self.head + self.len - 1) % CAPACITY] = Some(record);
        } else {
            self.push(record);
        }
        self.ordinal = ordinal;
        self.position = [x, y];
        self.down = buttons != 0;
        self.inside = kind != 3;
        Ok(CefPointerAdmission::Queued { ordinal, coalesced })
    }
    pub fn flush(&mut self, view: CefViewId, pipe: &mut impl Write) -> Result<(), WebError> {
        for _ in 0..TURN {
            let Some(record) = self.slots[self.head] else {
                break;
            };
            let bytes = record.encode(view);
            match pipe.write(&bytes) {
                Ok(BYTES) => {
                    self.slots[self.head] = None;
                    self.head = (self.head + 1) % CAPACITY;
                    self.len -= 1;
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    break;
                }
                Err(error) => return Err(error.into()),
                _ => return Err(WebError::Limit("partial atomic pointer control")),
            }
        }
        Ok(())
    }
}
#[derive(Debug, Default)]
pub(crate) struct Native {
    target: Option<Target>,
    ordinal: u64,
    inside: bool,
    down: bool,
    position: [i32; 2],
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Action {
    pub kind: u32,
    pub x: i32,
    pub y: i32,
    pub buttons: u32,
    pub capture_lost: bool,
}
impl Native {
    pub fn cancel(&mut self) -> bool {
        let active = self.inside || self.down;
        self.inside = false;
        self.down = false;
        active
    }
    pub fn observe(&mut self, target: Target) -> bool {
        if self.target == Some(target) {
            return false;
        }
        let cancel = self.inside || self.down;
        self.target = Some(target);
        self.inside = false;
        self.down = false;
        cancel
    }
    pub fn accept(
        &mut self,
        record: Record,
        target: Target,
        extent: [u32; 2],
    ) -> Result<Option<Action>, WebError> {
        if record.ordinal <= self.ordinal {
            return Err(WebError::Limit("duplicate or regressing pointer ordinal"));
        }
        self.ordinal = record.ordinal;
        if record.target != target {
            return Ok(None);
        }
        if record.kind != 4
            && (record.x < 0
                || record.y < 0
                || record.x as u32 >= extent[0]
                || record.y as u32 >= extent[1])
        {
            return Err(WebError::Limit("native pointer outside CSS view"));
        }
        if record.kind == 4 && !self.inside && !self.down {
            return Ok(None);
        }
        let mut action = Action {
            kind: record.kind,
            x: record.x,
            y: record.y,
            buttons: record.buttons,
            capture_lost: false,
        };
        match record.kind {
            0 if record.buttons == u32::from(self.down) => {
                self.inside = true;
                self.position = [record.x, record.y];
            }
            1 if self.inside && !self.down => {
                self.down = true;
                self.position = [record.x, record.y];
            }
            2 if self.inside && self.down => {
                self.down = false;
                self.position = [record.x, record.y];
            }
            3 | 4 => {
                action.x = self.position[0];
                action.y = self.position[1];
                action.capture_lost = self.down || record.kind == 4;
                self.down = false;
                self.inside = false;
            }
            _ => return Err(WebError::Limit("native pointer edge mismatch")),
        }
        Ok(Some(action))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn identity(document: u64, properties: u64) -> CefFrameIdentity {
        CefFrameIdentity::new(
            CefInstanceId::fresh().unwrap(),
            CefViewId::FIRST,
            0,
            1,
            document,
            properties,
        )
    }
    fn ready(identity: CefFrameIdentity) -> CefDocumentState {
        CefDocumentState::Ready {
            identity,
            through_sequence: 1,
        }
    }
    fn initialized() -> (Queue, CefFrameIdentity, CefPointerTarget) {
        let id = identity(1, 0);
        let mut q = Queue::default();
        q.observe(ready(id)).unwrap();
        (q, id, CefPointerTarget::from_frame(id))
    }
    fn records(bytes: &[u8]) -> Vec<Record> {
        bytes
            .as_chunks::<BYTES>()
            .0
            .iter()
            .map(|bytes| Record::decode(bytes).unwrap())
            .collect()
    }
    #[test]
    fn moves_coalesce_only_at_tail_edges_keep_coordinates_and_fifo() {
        let (mut q, _, target) = initialized();
        for event in [
            CefPointerEvent::Move { x: 1, y: 2 },
            CefPointerEvent::Move { x: 3, y: 4 },
            CefPointerEvent::LeftDown { x: 5, y: 6 },
            CefPointerEvent::Move { x: 7, y: 8 },
            CefPointerEvent::Move { x: 9, y: 10 },
            CefPointerEvent::LeftUp { x: 11, y: 12 },
            CefPointerEvent::Leave,
        ] {
            q.inject(target, event, [128, 96]).unwrap();
        }
        let mut bytes = Vec::new();
        q.flush(CefViewId::FIRST, &mut bytes).unwrap();
        let r = records(&bytes);
        assert_eq!(
            r.iter()
                .map(|r| (r.ordinal, r.kind, r.x, r.y, r.buttons))
                .collect::<Vec<_>>(),
            vec![
                (2, 0, 3, 4, 0),
                (3, 1, 5, 6, 1),
                (5, 0, 9, 10, 1),
                (6, 2, 11, 12, 0),
                (7, 3, 11, 12, 0)
            ]
        );
    }
    #[test]
    fn full_edges_backpressure_is_atomic_but_cancel_and_outside_pressed_cannot_stick() {
        let (mut q, _, target) = initialized();
        q.inject(target, CefPointerEvent::Move { x: 1, y: 1 }, [128, 96])
            .unwrap();
        for _ in 0..15 {
            q.inject(target, CefPointerEvent::LeftDown { x: 1, y: 1 }, [128, 96])
                .unwrap();
            q.inject(target, CefPointerEvent::LeftUp { x: 1, y: 1 }, [128, 96])
                .unwrap();
        }
        q.inject(target, CefPointerEvent::LeftDown { x: 1, y: 1 }, [128, 96])
            .unwrap();
        assert_eq!(q.len, 32);
        let before = q.ordinal;
        assert_eq!(
            q.inject(target, CefPointerEvent::LeftUp { x: 1, y: 1 }, [128, 96])
                .unwrap(),
            CefPointerAdmission::Backpressured
        );
        assert_eq!(q.ordinal, before);
        assert!(q.down);
        assert_eq!(
            q.inject(target, CefPointerEvent::Move { x: -1, y: 1 }, [128, 96])
                .unwrap(),
            CefPointerAdmission::Cancelled {
                ordinal: before + 1
            }
        );
        assert_eq!(q.len, 1);
        assert!(!q.down);
        let mut bytes = Vec::new();
        q.flush(CefViewId::FIRST, &mut bytes).unwrap();
        assert_eq!(records(&bytes)[0].kind, 4);
        q.inject(target, CefPointerEvent::Move { x: 2, y: 2 }, [128, 96])
            .unwrap();
        q.inject(target, CefPointerEvent::LeftDown { x: 2, y: 2 }, [128, 96])
            .unwrap();
        assert!(matches!(
            q.inject(target, CefPointerEvent::LeftUp { x: 128, y: 2 }, [128, 96])
                .unwrap(),
            CefPointerAdmission::Cancelled { .. }
        ));
        assert!(
            q.inject(
                target,
                CefPointerEvent::LeftDown { x: 128, y: 2 },
                [128, 96]
            )
            .is_err()
        );
    }
    #[test]
    fn property_pending_keeps_pressed_up_but_new_document_cancels_old_identity() {
        let (mut q, id, target) = initialized();
        q.inject(target, CefPointerEvent::Move { x: 1, y: 1 }, [701, 503])
            .unwrap();
        q.inject(target, CefPointerEvent::LeftDown { x: 1, y: 1 }, [701, 503])
            .unwrap();
        let mut before = Vec::new();
        q.flush(CefViewId::FIRST, &mut before).unwrap();
        let mut native = Native::default();
        native.observe(target.wire);
        for r in records(&before) {
            native.accept(r, target.wire, [701, 503]).unwrap();
        }
        let property = CefFrameIdentity::new(id.instance(), CefViewId::FIRST, 0, 1, 1, 99);
        q.observe(CefDocumentState::Pending(property)).unwrap();
        assert_eq!(q.target(), Some(target));
        q.inject(
            target,
            CefPointerEvent::LeftUp { x: 700, y: 502 },
            [701, 503],
        )
        .unwrap();
        let mut bytes = Vec::new();
        q.flush(CefViewId::FIRST, &mut bytes).unwrap();
        let up = native
            .accept(records(&bytes)[0], target.wire, [701, 503])
            .unwrap()
            .unwrap();
        assert_eq!((up.kind, up.buttons), (2, 0));
        q.observe(ready(property)).unwrap();
        q.inject(target, CefPointerEvent::LeftDown { x: 1, y: 1 }, [701, 503])
            .unwrap();
        let new = CefFrameIdentity::new(id.instance(), CefViewId::FIRST, 0, 1, 2, 0);
        q.observe(CefDocumentState::Pending(new)).unwrap();
        assert_eq!(q.target(), None);
        assert_eq!(q.len, 1);
        assert!(
            q.inject(target, CefPointerEvent::LeftUp { x: 1, y: 1 }, [701, 503])
                .is_err()
        );
        q.observe(ready(new)).unwrap();
        let newtarget = CefPointerTarget::from_frame(new);
        assert!(
            q.inject(
                newtarget,
                CefPointerEvent::LeftUp { x: 1, y: 1 },
                [701, 503]
            )
            .is_err()
        );
        assert!(native.observe(newtarget.wire));
        let mut old = records(&before)[1];
        old.ordinal = 100;
        assert!(
            native
                .accept(old, newtarget.wire, [701, 503])
                .unwrap()
                .is_none()
        );
        assert!(native.accept(old, newtarget.wire, [701, 503]).is_err());
    }
    #[test]
    fn exact_wire_bounds_duplicate_ordinals_stop_and_overflow() {
        let (mut q, _, target) = initialized();
        q.inject(target, CefPointerEvent::Move { x: 1, y: 2 }, [128, 96])
            .unwrap();
        let mut out = Vec::new();
        q.flush(CefViewId::FIRST, &mut out).unwrap();
        let record = records(&out)[0];
        assert_eq!(
            Record::decode(&record.encode(CefViewId::FIRST)).unwrap(),
            record
        );
        for (at, value) in [(0, 0), (8, 3), (28, 0), (44, 8), (56, 2), (60, 1)] {
            let mut bytes = record.encode(CefViewId::FIRST);
            bytes[at] = value;
            assert!(Record::decode(&bytes).is_err());
        }
        assert!(Record::decode(&out[..BYTES - 1]).is_err());
        let mut n = Native::default();
        n.observe(target.wire);
        n.accept(record, target.wire, [128, 96]).unwrap();
        assert!(n.accept(record, target.wire, [128, 96]).is_err());
        q.restore_ordinal(u64::MAX);
        assert!(
            q.inject(target, CefPointerEvent::Move { x: 3, y: 4 }, [128, 96])
                .is_err()
        );
        assert_eq!(q.position, [1, 2]);
        assert_eq!(q.len, 0);
        q.stop();
        assert_eq!(q.target(), None);
        assert!(!q.pending());
    }
    struct Writer {
        kind: ErrorKind,
        partial: bool,
    }
    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.partial {
                Ok(bytes.len() - 1)
            } else {
                Err(self.kind.into())
            }
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn io_backpressure_signals_and_partial_write_keep_exact_record_and_turn_budget() {
        let (mut q, _, target) = initialized();
        q.inject(target, CefPointerEvent::Move { x: 1, y: 1 }, [128, 96])
            .unwrap();
        for _ in 0..9 {
            q.inject(target, CefPointerEvent::LeftDown { x: 1, y: 1 }, [128, 96])
                .unwrap();
            q.inject(target, CefPointerEvent::LeftUp { x: 1, y: 1 }, [128, 96])
                .unwrap();
        }
        let first = q.slots[q.head];
        for kind in [ErrorKind::WouldBlock, ErrorKind::Interrupted] {
            q.flush(
                CefViewId::FIRST,
                &mut Writer {
                    kind,
                    partial: false,
                },
            )
            .unwrap();
            assert_eq!(q.slots[q.head], first);
            assert_eq!(q.len, 19);
        }
        assert!(
            q.flush(
                CefViewId::FIRST,
                &mut Writer {
                    kind: ErrorKind::Other,
                    partial: true
                }
            )
            .is_err()
        );
        assert_eq!(q.slots[q.head], first);
        let mut out = Vec::new();
        q.flush(CefViewId::FIRST, &mut out).unwrap();
        assert_eq!(out.len(), TURN * BYTES);
        assert_eq!(q.len, 11);
    }
}
#[cfg(test)]
mod pipe_tests {
    use super::*;
    use std::{fs::File, io::Read, os::fd::OwnedFd};
    #[test]
    fn real_pipe_backpressure_retains_edges_and_required_controls_precede_eight_pointer_records() {
        let (read, write) = std::io::pipe().unwrap();
        let mut read = File::from(OwnedFd::from(read));
        let mut write = File::from(OwnedFd::from(write));
        for file in [&read, &write] {
            let flags = rustix::fs::fcntl_getfl(file).unwrap();
            rustix::fs::fcntl_setfl(file, flags | rustix::fs::OFlags::NONBLOCK).unwrap();
        }
        let mut filled = 0;
        loop {
            match write.write(&[0; 4096]) {
                Ok(4096) => filled += 4096,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                other => panic!("fill {other:?}"),
            };
            assert!(filled <= 2 * 1024 * 1024);
        }
        println!("POINTER_CPU nonblocking_pipe_filled4096_bytes={filled} no_capacity_change=true");
        let id = CefFrameIdentity::new(
            CefInstanceId::fresh().unwrap(),
            CefViewId::FIRST,
            0,
            1,
            1,
            0,
        );
        let target = CefPointerTarget::from_frame(id);
        let mut q = Queue::default();
        q.observe(CefDocumentState::Ready {
            identity: id,
            through_sequence: 1,
        })
        .unwrap();
        q.inject(target, CefPointerEvent::Move { x: 1, y: 1 }, [128, 96])
            .unwrap();
        for _ in 0..6 {
            q.inject(target, CefPointerEvent::LeftDown { x: 1, y: 1 }, [128, 96])
                .unwrap();
            q.inject(target, CefPointerEvent::LeftUp { x: 1, y: 1 }, [128, 96])
                .unwrap();
        }
        q.flush(CefViewId::FIRST, &mut write).unwrap();
        assert_eq!(q.len, 13);
        let mut buf = [0; 4096];
        let mut consumed = 0;
        loop {
            match read.read(&mut buf) {
                Ok(n) if n > 0 => consumed += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                other => panic!("drain {other:?}"),
            }
        }
        assert_eq!(consumed, filled);
        let view = crate::cef_ipc::viewport_control(
            CefViewId::FIRST,
            crate::CefViewport::new([128, 96], 120).unwrap(),
            2,
        );
        let spectrum = crate::audio::spectrum_control(
            &[0.; 128],
            1,
            std::time::Duration::ZERO,
            crate::AudioState::Running,
            false,
        );
        let mut priority = crate::cef_control::Priority::default();
        priority.viewport(CefViewId::FIRST, view).unwrap();
        priority.spectrum(spectrum);
        assert!(priority.flush(&mut write).unwrap());
        q.flush(CefViewId::FIRST, &mut write).unwrap();
        assert_eq!(q.len, 5);
        let mut bytes = Vec::new();
        loop {
            match read.read(&mut buf) {
                Ok(n) if n > 0 => bytes.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                other => panic!("read {other:?}"),
            }
        }
        let priority_end = crate::cef_ipc::VIEWPORT_BYTES + crate::audio::SPECTRUM_CONTROL_BYTES;
        assert_eq!(&bytes[..crate::cef_ipc::VIEWPORT_BYTES], &view);
        assert_eq!(
            &bytes[crate::cef_ipc::VIEWPORT_BYTES..priority_end],
            &spectrum
        );
        assert_eq!(bytes.len(), priority_end + TURN * BYTES);
        for (index, packet) in bytes[priority_end..]
            .as_chunks::<BYTES>()
            .0
            .iter()
            .enumerate()
        {
            assert_eq!(Record::decode(packet).unwrap().ordinal, index as u64 + 1);
        }
    }
}
#[cfg(test)]
mod cancellation_tests {
    use super::*;
    #[test]
    fn sent_down_cancel_rejects_older_down_and_trailing_up_before_fresh_click() {
        let target = Target {
            epoch: 0,
            generation: 1,
            document: 1,
        };
        let mut native = Native::default();
        native.observe(target);
        let make = |ordinal, kind, buttons| Record {
            target,
            ordinal,
            kind,
            x: 10,
            y: 20,
            buttons,
        };
        native.accept(make(1, 0, 0), target, [128, 96]).unwrap();
        let down = make(2, 1, 1);
        native.accept(down, target, [128, 96]).unwrap();
        assert!(native.down);
        let cancelled = native
            .accept(make(3, 4, 0), target, [128, 96])
            .unwrap()
            .unwrap();
        assert!(cancelled.capture_lost);
        assert!(!native.down);
        assert!(!native.inside);
        assert!(native.accept(down, target, [128, 96]).is_err());
        assert!(!native.down);
        assert!(native.accept(make(4, 2, 0), target, [128, 96]).is_err());
        assert!(!native.down);
        native.accept(make(5, 0, 0), target, [128, 96]).unwrap();
        native.accept(make(6, 1, 1), target, [128, 96]).unwrap();
        let up = native
            .accept(make(7, 2, 0), target, [128, 96])
            .unwrap()
            .unwrap();
        assert_eq!((up.kind, up.buttons), (2, 0));
        assert!(!native.down);
    }
    #[test]
    fn outside_unpressed_hover_cancels_and_cannot_arm_a_trailing_up() {
        let id = CefFrameIdentity::new(
            CefInstanceId::fresh().unwrap(),
            CefViewId::FIRST,
            0,
            1,
            1,
            0,
        );
        let target = CefPointerTarget::from_frame(id);
        let mut q = Queue::default();
        q.observe(CefDocumentState::Ready {
            identity: id,
            through_sequence: 1,
        })
        .unwrap();
        q.inject(target, CefPointerEvent::Move { x: 1, y: 1 }, [701, 503])
            .unwrap();
        assert!(matches!(
            q.inject(target, CefPointerEvent::Move { x: 701, y: 1 }, [701, 503])
                .unwrap(),
            CefPointerAdmission::Cancelled { .. }
        ));
        assert!(!q.inside);
        assert!(!q.down);
        assert!(
            q.inject(target, CefPointerEvent::LeftUp { x: 1, y: 1 }, [701, 503])
                .is_err()
        );
        q.inject(target, CefPointerEvent::Move { x: 1, y: 1 }, [701, 503])
            .unwrap();
        assert!(
            q.inject(target, CefPointerEvent::LeftDown { x: 1, y: 1 }, [701, 503])
                .is_ok()
        );
    }
}
