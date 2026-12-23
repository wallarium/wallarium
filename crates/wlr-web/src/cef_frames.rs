//! The instance's frame channel: one socket carries the records of every view,
//! each addressed by view number; CPU memfd and GPU slot publication keeps
//! exactly two ACK-tracked credits per view and the host a bounded inbox per view.
//! No mapping or borrowed cross-process pixel memory enters Rust references.
use crate::{
    CefDocumentState, CefFrameIdentity, CefInstanceId, CefViewId, WebError,
    cef_damage::{Damage, Rect},
    cef_gpu_frames::{SlotFrame, SlotTable, ViewSlotTables},
    cef_ipc::{CanvasId, Header, OwnedPaint, PaintPixels, PaintStorage, frame_bytes},
};
use rustix::{fs, io, net};
use std::{
    fs::File,
    io::{IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::fd::{AsFd, OwnedFd},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

const SEALS: fs::SealFlags = fs::SealFlags::WRITE
    .union(fs::SealFlags::GROW)
    .union(fs::SealFlags::SHRINK)
    .union(fs::SealFlags::SEAL);
const CHUNK: usize = 64 * 1024;
const WORK_BYTES: usize = 2 * 1024 * 1024;
/// Every channel record: body, view number at [`VIEW_AT`], four reserved zero bytes.
const NOTICE_BYTES: usize = 120;
const VIEW_AT: usize = 112;
const FRAME_MAGIC: &[u8; 8] = b"WLFRAME6";
const ACK_MAGIC: &[u8; 8] = b"WLFACK06";
const DOCUMENT_MAGIC: &[u8; 8] = b"WLDOC004";
const ACTIVATION_MAGIC: &[u8; 8] = b"WLACT004";
/// Packets one drain reads at most: legitimate traffic is bounded by two credits
/// and coalesced records per view, so the bound only stops a peer that keeps
/// writing packets for closed views from holding the host in one drain.
const DRAIN_PACKETS: usize = 64;

/// Writes the addressed view of a channel record; reserved bytes stay zero.
fn put_record_view(bytes: &mut [u8; NOTICE_BYTES], view: CefViewId) {
    crate::cef_ipc::put_view_field(bytes, VIEW_AT, view);
}
/// Reads the addressed view of a channel record and checks its reserved bytes.
fn record_view(bytes: &[u8; NOTICE_BYTES]) -> Result<CefViewId, WebError> {
    if bytes[VIEW_AT + 4..].iter().any(|byte| *byte != 0) {
        return Err(WebError::Limit(
            "CEF frame record reserved bytes are not zero",
        ));
    }
    crate::cef_ipc::view_field(bytes, VIEW_AT)
}
#[derive(Debug)]
pub(crate) enum Pixels {
    Cpu(Vec<u8>),
    Gpu(GpuPaint),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GpuPaint {
    pub(crate) slot: u32,
    /// Activation can assign a new publication sequence to a held paint.
    pub(crate) copy_sequence: u64,
}

const GPU_FLAG: u32 = 1 << 3;
const GPU_SLOT_SHIFT: u32 = 4;
const GPU_SLOT_MASK: u32 = 7 << GPU_SLOT_SHIFT;
const WORK_TIME: Duration = Duration::from_millis(2);
#[derive(Clone, Copy)]
struct PublicationFlags {
    document_ready: bool,
    activation: u8,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Notice {
    view: CefViewId,
    epoch: u64,
    serial: u64,
    generation: u64,
    sequence: u64,
    nanos: u64,
    width: u32,
    height: u32,
    slot: u32,
    bytes: u32,
    base_sequence: u64,
    rect: Rect,
    full: bool,
    document: u64,
    properties: u64,
    ready_barrier: bool,
    activation: u8,
    gpu: Option<GpuPaint>,
}
impl Notice {
    fn encode(self, ack: bool) -> [u8; NOTICE_BYTES] {
        let mut b = [0; NOTICE_BYTES];
        b[..8].copy_from_slice(if ack { ACK_MAGIC } else { FRAME_MAGIC });
        for (at, value) in [
            (8, self.epoch),
            (16, self.serial),
            (24, self.generation),
            (32, self.sequence),
            (40, self.nanos),
        ] {
            b[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        for (at, value) in [
            (48, self.width),
            (52, self.height),
            (56, self.slot),
            (60, self.bytes),
        ] {
            b[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        let source_sequence = self.gpu.map_or(self.base_sequence, |gpu| gpu.copy_sequence);
        b[64..72].copy_from_slice(&source_sequence.to_le_bytes());
        for (at, value) in [
            (72, self.rect.x),
            (76, self.rect.y),
            (80, self.rect.width),
            (84, self.rect.height),
            (88, u32::from(self.full)),
        ] {
            b[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        let gpu = self
            .gpu
            .map_or(0, |gpu| GPU_FLAG | (gpu.slot << GPU_SLOT_SHIFT));
        let flags = u32::from(self.ready_barrier) | (u32::from(self.activation) << 1) | gpu;
        b[92..96].copy_from_slice(&flags.to_le_bytes());
        b[96..104].copy_from_slice(&self.document.to_le_bytes());
        b[104..112].copy_from_slice(&self.properties.to_le_bytes());
        put_record_view(&mut b, self.view);
        b
    }
    fn decode(b: [u8; NOTICE_BYTES], ack: bool) -> Result<Self, WebError> {
        if &b[..8] != if ack { ACK_MAGIC } else { FRAME_MAGIC } {
            return Err(WebError::Limit("invalid immutable frame message magic"));
        }
        let view = record_view(&b)?;
        let u64_at = |at| {
            u64::from_le_bytes([
                b[at],
                b[at + 1],
                b[at + 2],
                b[at + 3],
                b[at + 4],
                b[at + 5],
                b[at + 6],
                b[at + 7],
            ])
        };
        let u32_at = |at| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        let flags = u32_at(92);
        let gpu = (flags & GPU_FLAG != 0).then(|| GpuPaint {
            slot: (flags & GPU_SLOT_MASK) >> GPU_SLOT_SHIFT,
            copy_sequence: u64_at(64),
        });
        let n = Self {
            view,
            epoch: u64_at(8),
            serial: u64_at(16),
            generation: u64_at(24),
            sequence: u64_at(32),
            nanos: u64_at(40),
            width: u32_at(48),
            height: u32_at(52),
            slot: u32_at(56),
            bytes: u32_at(60),
            base_sequence: if gpu.is_some() { 0 } else { u64_at(64) },
            rect: Rect {
                x: u32_at(72),
                y: u32_at(76),
                width: u32_at(80),
                height: u32_at(84),
            },
            full: u32_at(88) == 1,
            document: u64_at(96),
            properties: u64_at(104),
            ready_barrier: flags & 1 != 0,
            activation: ((flags >> 1) & 3) as u8,
            gpu,
        };
        frame_bytes(n.width, n.height)?;
        n.rect.validate(n.width, n.height)?;
        if n.slot >= 2
            || n.serial == 0
            || n.sequence == 0
            || match n.gpu {
                Some(gpu) => {
                    gpu.slot >= crate::cef_gpu_frames::SLOTS
                        || gpu.copy_sequence == 0
                        || gpu.copy_sequence > n.sequence
                        || n.bytes != 0
                        || !n.full
                        || n.activation != 0
                }
                None => flags & GPU_SLOT_MASK != 0 || n.rect.bytes() != n.bytes as usize,
            }
            || u32_at(88) > 1
            || flags & !(7 | GPU_FLAG | GPU_SLOT_MASK) != 0
            || n.activation > 2
            || (n.activation != 0 && (!n.full || n.ready_barrier))
            || n.document == 0
            || (n.ready_barrier && !n.full)
            || (n.full && (n.base_sequence != 0 || n.rect != Rect::full(n.width, n.height)))
            || (!n.full && (n.base_sequence == 0 || n.base_sequence >= n.sequence))
        {
            return Err(WebError::Limit(
                "invalid immutable frame extent/credit/length",
            ));
        }
        Ok(n)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DocumentPending {
    view: CefViewId,
    epoch: u64,
    generation: u64,
    document: u64,
    properties: u64,
}
impl DocumentPending {
    /// Whether `next` moves back from this record: the sender refuses to queue
    /// such a record and a receiver queue refuses to coalesce it over this one.
    fn regressed_by(self, next: Self) -> bool {
        next.view != self.view
            || next.epoch != self.epoch
            || next.generation < self.generation
            || next.document < self.document
            || (next.document == self.document && next.properties < self.properties)
    }
    fn encode(self) -> [u8; NOTICE_BYTES] {
        let mut bytes = [0; NOTICE_BYTES];
        bytes[..8].copy_from_slice(DOCUMENT_MAGIC);
        for (offset, value) in [
            (8, self.epoch),
            (16, self.generation),
            (24, self.document),
            (32, self.properties),
        ] {
            bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        put_record_view(&mut bytes, self.view);
        bytes
    }
    fn decode(bytes: [u8; NOTICE_BYTES]) -> Result<Self, WebError> {
        let read = |offset| {
            let mut value = [0; 8];
            value.copy_from_slice(&bytes[offset..offset + 8]);
            u64::from_le_bytes(value)
        };
        let value = Self {
            view: record_view(&bytes)?,
            epoch: read(8),
            generation: read(16),
            document: read(24),
            properties: read(32),
        };
        if &bytes[..8] != DOCUMENT_MAGIC
            || bytes[40..VIEW_AT].iter().any(|byte| *byte != 0)
            || value.generation == 0
            || value.document == 0
        {
            return Err(WebError::Limit("invalid CEF document Pending record"));
        }
        Ok(value)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActivationPending {
    document: DocumentPending,
    floor: u64,
}
impl ActivationPending {
    fn encode(self) -> [u8; NOTICE_BYTES] {
        let mut bytes = self.document.encode();
        bytes[..8].copy_from_slice(ACTIVATION_MAGIC);
        bytes[40..48].copy_from_slice(&self.floor.to_le_bytes());
        bytes
    }
    fn decode(mut bytes: [u8; NOTICE_BYTES]) -> Result<Self, WebError> {
        if &bytes[..8] != ACTIVATION_MAGIC {
            return Err(WebError::Limit("invalid activation control magic"));
        }
        let floor = u64::from_le_bytes(bytes[40..48].try_into().expect("fixed control bytes"));
        bytes[40..48].fill(0);
        bytes[..8].copy_from_slice(DOCUMENT_MAGIC);
        Ok(Self {
            document: DocumentPending::decode(bytes)?,
            floor,
        })
    }
}
/// A record the host channel read, decoded and addressed to one view.
#[derive(Debug)]
enum Record {
    Frame(Notice, Option<File>),
    Document(DocumentPending),
    Activation(ActivationPending),
}
impl Record {
    fn decode((bytes, file): Packet) -> Result<Self, WebError> {
        Ok(if &bytes[..8] == DOCUMENT_MAGIC {
            Self::Document(DocumentPending::decode(bytes)?)
        } else if &bytes[..8] == ACTIVATION_MAGIC {
            Self::Activation(ActivationPending::decode(bytes)?)
        } else {
            Self::Frame(Notice::decode(bytes, false)?, file)
        })
    }
    fn view(&self) -> CefViewId {
        match self {
            Self::Frame(notice, _) => notice.view,
            Self::Document(pending) => pending.view,
            Self::Activation(pending) => pending.document.view,
        }
    }
}

pub(crate) fn pair() -> Result<(File, File), WebError> {
    let (host, helper) = net::socketpair(
        net::AddressFamily::UNIX,
        net::SocketType::SEQPACKET,
        net::SocketFlags::NONBLOCK | net::SocketFlags::CLOEXEC,
        None,
    )
    .map_err(std::io::Error::from)?;
    Ok((host.into(), helper.into()))
}
fn send(socket: &File, data: &[u8; NOTICE_BYTES], file: Option<&File>) -> Result<bool, WebError> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = net::SendAncillaryBuffer::new(&mut space);
    let borrowed = file.map(AsFd::as_fd);
    let fds = borrowed.as_slice();
    if !fds.is_empty() && !control.push(net::SendAncillaryMessage::ScmRights(fds)) {
        return Err(WebError::Limit("frame ancillary capacity"));
    }
    match net::sendmsg(
        socket,
        &[IoSlice::new(data)],
        &mut control,
        net::SendFlags::DONTWAIT | net::SendFlags::NOSIGNAL,
    ) {
        Ok(NOTICE_BYTES) => Ok(true),
        Ok(_) => Err(WebError::Limit("short immutable frame packet")),
        Err(io::Errno::AGAIN | io::Errno::INTR) => Ok(false),
        Err(e) => Err(std::io::Error::from(e).into()),
    }
}
type Packet = ([u8; NOTICE_BYTES], Option<File>);

fn frame_eof() -> WebError {
    std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "immutable frame transport returned no packet data",
    )
    .into()
}

fn receive(socket: &File, want_fd: bool) -> Result<Option<Packet>, WebError> {
    let mut bytes = [0; NOTICE_BYTES];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(8))];
    let mut control = net::RecvAncillaryBuffer::new(&mut space);
    let result = match net::recvmsg(
        socket,
        &mut [IoSliceMut::new(&mut bytes)],
        &mut control,
        net::RecvFlags::DONTWAIT | net::RecvFlags::CMSG_CLOEXEC,
    ) {
        Ok(r) => r,
        Err(io::Errno::AGAIN | io::Errno::INTR) => return Ok(None),
        Err(e) => return Err(std::io::Error::from(e).into()),
    };
    // This RAII ancillary owner and its iterators close all received rights on EVERY
    // error path, including truncated control data and excess/malformed descriptors.
    if result.bytes == 0 {
        return Err(frame_eof());
    }
    if result.bytes != NOTICE_BYTES
        || result
            .flags
            .intersects(net::ReturnFlags::TRUNC | net::ReturnFlags::CTRUNC)
    {
        return Err(WebError::Limit(
            "truncated immutable frame/ancillary packet",
        ));
    }
    let mut received: Option<OwnedFd> = None;
    let mut count = 0;
    for message in control.drain() {
        match message {
            net::RecvAncillaryMessage::ScmRights(rights) => {
                for fd in rights {
                    count += 1;
                    if received.is_none() {
                        received = Some(fd);
                    }
                }
            }
            _ => {
                return Err(WebError::Limit(
                    "unexpected immutable frame ancillary message",
                ));
            }
        }
    }
    let flags = u32::from_le_bytes(bytes[92..96].try_into().expect("fixed flags size"));
    let expected_fd = want_fd
        && &bytes[..8] != DOCUMENT_MAGIC
        && &bytes[..8] != ACTIVATION_MAGIC
        && flags & GPU_FLAG == 0;
    if count != usize::from(expected_fd) {
        return Err(WebError::Limit(
            "immutable frame requires exact descriptor count",
        ));
    }
    Ok(Some((bytes, received.map(File::from))))
}
fn validate_file(file: &File, bytes: usize) -> Result<(), WebError> {
    let stat = fs::fstat(file).map_err(std::io::Error::from)?;
    if fs::FileType::from_raw_mode(stat.st_mode) != fs::FileType::RegularFile
        || stat.st_size != bytes as i64
        || !fs::fcntl_get_seals(file)
            .map_err(std::io::Error::from)?
            .contains(SEALS)
        || !io::fcntl_getfd(file)
            .map_err(std::io::Error::from)?
            .contains(io::FdFlags::CLOEXEC)
    {
        return Err(WebError::Limit(
            "immutable paint fd type/size/seals/CLOEXEC mismatch",
        ));
    }
    Ok(())
}
#[derive(Debug)]
enum Slot {
    Free,
    Reserved,
    Preparing {
        notice: Notice,
        file: File,
        pixels: Vec<u8>,
        offset: usize,
    },
    Ready {
        notice: Notice,
        file: Option<File>,
    },
    InFlight {
        notice: Notice,
        _file: Option<File>,
    },
}
/// Helper end of the instance's frame channel: owns the socket every view
/// publishes through and hands each received ACK to the sender of its view.
#[derive(Debug)]
pub(crate) struct PublishChannel {
    socket: File,
}
impl PublishChannel {
    pub(crate) fn new(socket: File) -> Self {
        Self { socket }
    }
    /// Reads queued ACKs and gives each to the sender of its view. An ACK for a
    /// closed view (issued, no open sender) is dropped: the host sent it before
    /// it learned of the closing. An ACK for a view never issued — numbered
    /// above `issued` — is a protocol violation.
    pub(crate) fn dispatch_acks(
        &self,
        senders: &mut [&mut FrameSender],
        issued: CefViewId,
    ) -> Result<(), WebError> {
        for _ in 0..8 * senders.len().max(1) {
            let Some((bytes, _)) = receive(&self.socket, false)? else {
                break;
            };
            let ack = Notice::decode(bytes, true)?;
            if ack.view > issued {
                return Err(WebError::Limit("frame ACK for an unissued view"));
            }
            if let Some(sender) = senders.iter_mut().find(|sender| sender.view == ack.view) {
                sender.acknowledge(ack)?;
            }
        }
        Ok(())
    }
}

/// Publication state of one view: two credits, serial, prepared and published
/// canvas and its coalesced document/activation records.
#[derive(Debug)]
pub(crate) struct FrameSender {
    view: CefViewId,
    epoch: u64,
    serial: u64,
    slots: [Slot; 2],
    last_serial: [u64; 2],
    recycled: Vec<Pixels>,
    metrics: crate::cef_metrics::IoMetrics,
    prepared: Option<CanvasId>,
    published: Option<CanvasId>,
    prepared_patch_base: bool,
    published_patch_base: bool,
    document: Option<DocumentPending>,
    pending_status: Option<DocumentPending>,
    pending_activation: Option<ActivationPending>,
}
impl FrameSender {
    pub(crate) fn new(view: CefViewId, epoch: u64) -> Self {
        Self {
            view,
            epoch,
            serial: 0,
            slots: [Slot::Free, Slot::Free],
            last_serial: [0; 2],
            recycled: Vec::with_capacity(2),
            metrics: crate::cef_metrics::IoMetrics::new("pwrite", false),
            prepared: None,
            published: None,
            prepared_patch_base: false,
            published_patch_base: false,
            document: None,
            pending_status: None,
            pending_activation: None,
        }
    }
    pub(crate) fn trace(&mut self, enabled: bool) {
        self.metrics = crate::cef_metrics::IoMetrics::new("pwrite", enabled);
    }
    pub(crate) fn has_credit(&self) -> bool {
        self.slots.iter().any(|s| matches!(s, Slot::Free))
    }
    pub(crate) fn take_recycled(&mut self) -> Option<Pixels> {
        self.recycled.pop()
    }
    pub(crate) fn published_sequence(&self) -> Option<u64> {
        self.published.map(|id| id.sequence)
    }
    /// Navigation/resize cancels only unsent files; in-flight descriptors retain
    /// their exact credit until the normal receiver ACK/discard completes.
    pub(crate) fn discard_unpublished(&mut self) {
        for slot in &mut self.slots {
            if matches!(slot, Slot::Preparing { .. } | Slot::Ready { .. }) {
                let previous = std::mem::replace(slot, Slot::Free);
                match previous {
                    Slot::Preparing { pixels, .. } => self.recycled.push(Pixels::Cpu(pixels)),
                    Slot::Ready {
                        notice: Notice { gpu: Some(gpu), .. },
                        ..
                    } => {
                        self.recycled.push(Pixels::Gpu(gpu));
                    }
                    _ => {}
                }
            }
        }
        self.prepared = self.published;
        self.prepared_patch_base = self.published_patch_base;
    }
    pub(crate) fn document_pending(
        &mut self,
        generation: u64,
        document: u64,
        properties: u64,
    ) -> Result<(), WebError> {
        let next = DocumentPending {
            view: self.view,
            epoch: self.epoch,
            generation,
            document,
            properties,
        };
        if document == 0
            || generation == 0
            || self.document.is_some_and(|old| old.regressed_by(next))
        {
            return Err(WebError::Limit("stale CEF sender document identity"));
        }
        if self.document == Some(next) {
            return Ok(());
        }
        self.discard_unpublished();
        self.document = Some(next);
        self.pending_status = Some(next);
        self.pending_activation = None;
        Ok(())
    }
    pub(crate) fn activation_pending(
        &mut self,
        generation: u64,
        document: u64,
        properties: u64,
        floor: u64,
    ) -> Result<(), WebError> {
        self.document_pending(generation, document, properties)?;
        self.discard_unpublished();
        self.pending_activation = Some(ActivationPending {
            document: DocumentPending {
                view: self.view,
                epoch: self.epoch,
                generation,
                document,
                properties,
            },
            floor,
        });
        Ok(())
    }
    pub(crate) fn begin_activation(
        &mut self,
        header: Header,
        pixels: Vec<u8>,
        document: u64,
        properties: u64,
        kind: u8,
    ) -> Result<(), WebError> {
        if !(1..=2).contains(&kind) {
            return Err(WebError::Limit("invalid activation kind"));
        }
        self.begin_inner(
            header,
            Pixels::Cpu(pixels),
            Damage::Full,
            document,
            properties,
            PublicationFlags {
                document_ready: false,
                activation: kind,
            },
        )
    }
    #[cfg(test)]
    pub(crate) fn begin(&mut self, header: Header, pixels: Vec<u8>) -> Result<(), WebError> {
        self.begin_damage(header, pixels, Damage::Full)
    }
    #[cfg(test)]
    pub(crate) fn begin_damage(
        &mut self,
        header: Header,
        pixels: Vec<u8>,
        damage: Damage,
    ) -> Result<(), WebError> {
        self.begin_view_damage(header, Pixels::Cpu(pixels), damage, 1, 0, false)
    }
    pub(crate) fn begin_view_damage(
        &mut self,
        header: Header,
        pixels: Pixels,
        damage: Damage,
        document: u64,
        properties: u64,
        ready_barrier: bool,
    ) -> Result<(), WebError> {
        self.begin_inner(
            header,
            pixels,
            damage,
            document,
            properties,
            PublicationFlags {
                document_ready: ready_barrier,
                activation: 0,
            },
        )
    }
    fn begin_inner(
        &mut self,
        header: Header,
        pixels: Pixels,
        damage: Damage,
        document: u64,
        properties: u64,
        flags: PublicationFlags,
    ) -> Result<(), WebError> {
        let PublicationFlags {
            document_ready: ready_barrier,
            activation,
        } = flags;
        self.document_pending(header.generation, document, properties)?;
        let index = self
            .slots
            .iter()
            .position(|s| matches!(s, Slot::Free))
            .ok_or(WebError::Limit("immutable frame credit exhausted"))?;
        let expected = frame_bytes(header.width, header.height)?;
        let gpu = match &pixels {
            Pixels::Cpu(bytes)
                if bytes.len() == expected && header.payload as usize == expected =>
            {
                None
            }
            Pixels::Gpu(gpu)
                if gpu.slot < crate::cef_gpu_frames::SLOTS
                    && (1..=header.sequence).contains(&gpu.copy_sequence)
                    && header.payload == 0
                    && activation == 0 =>
            {
                Some(*gpu)
            }
            _ => return Err(WebError::Limit("invalid frame publication pixels")),
        };
        if header.kind != crate::cef_ipc::Kind::Frame {
            return Err(WebError::Limit("invalid frame publication"));
        }
        // Reserve BEFORE creation: Preparing, unsent, in-flight and host partial-copy
        // ownership all spend this SAME credit. There is never a third distinct file.
        self.slots[index] = Slot::Reserved;
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or(WebError::Limit("frame publication serial exhausted"))?;
        let predecessor = self.prepared.filter(|id| {
            self.prepared_patch_base
                && id.epoch == self.epoch
                && id.generation == header.generation
                && id.width == header.width
                && id.height == header.height
                && id.document == document
                && id.properties == properties
        });
        if self
            .prepared
            .is_some_and(|id| header.sequence <= id.sequence)
        {
            return Err(WebError::Limit("nonmonotonic prepared paint"));
        }
        let (rect, full) = match (
            predecessor,
            if ready_barrier || activation != 0 || gpu.is_some() {
                Damage::Full
            } else {
                damage
            },
        ) {
            (Some(_), Damage::Rect(rect)) => (rect.validate(header.width, header.height)?, false),
            _ => (Rect::full(header.width, header.height), true),
        };
        let notice = Notice {
            view: self.view,
            epoch: self.epoch,
            serial: self.serial,
            generation: header.generation,
            sequence: header.sequence,
            nanos: header.nanos,
            width: header.width,
            height: header.height,
            slot: index as u32,
            bytes: if gpu.is_some() {
                0
            } else {
                rect.bytes() as u32
            },
            base_sequence: if full {
                0
            } else {
                predecessor.map_or(0, |id| id.sequence)
            },
            rect,
            full,
            document,
            properties,
            ready_barrier,
            activation,
            gpu,
        };
        let slot = match pixels {
            Pixels::Cpu(pixels) => {
                let file: File = fs::memfd_create(
                    c"wlr-web-frame",
                    fs::MemfdFlags::CLOEXEC | fs::MemfdFlags::ALLOW_SEALING,
                )
                .map_err(std::io::Error::from)?
                .into();
                fs::ftruncate(&file, notice.bytes as u64).map_err(std::io::Error::from)?;
                Slot::Preparing {
                    notice,
                    file,
                    pixels,
                    offset: 0,
                }
            }
            Pixels::Gpu(_) => Slot::Ready { notice, file: None },
        };
        self.prepared = Some(CanvasId {
            epoch: self.epoch,
            generation: header.generation,
            sequence: header.sequence,
            width: header.width,
            height: header.height,
            document,
            properties,
        });
        self.prepared_patch_base = activation == 0 && gpu.is_none();
        self.last_serial[index] = self.serial;
        self.slots[index] = slot;
        Ok(())
    }
    /// Returns the credit of the exact in-flight publication the host ACKed.
    fn acknowledge(&mut self, ack: Notice) -> Result<(), WebError> {
        let index = ack.slot as usize;
        if ack.epoch != self.epoch || ack.serial < self.last_serial[index] {
            return Ok(());
        }
        match &self.slots[index] {
            Slot::InFlight { notice, .. } if *notice == ack => {
                if let Some(gpu) = notice.gpu {
                    self.recycled.push(Pixels::Gpu(gpu));
                }
                self.slots[index] = Slot::Free;
            }
            Slot::Free if ack.serial == self.last_serial[index] => {}
            _ => {
                return Err(WebError::Limit(
                    "frame ACK does not match current credit/publication",
                ));
            }
        }
        Ok(())
    }
    /// Sends pending records and publications through the instance channel.
    /// A full channel stops this view's writing until the next tick.
    pub(crate) fn tick(&mut self, channel: &PublishChannel) -> Result<(), WebError> {
        use crate::cef_metrics::WriterStop;

        self.metrics.service();
        if let Some(status) = self.pending_status {
            if !send(&channel.socket, &status.encode(), None)? {
                self.metrics.writer_stop(WriterStop::SendBlocked);
                return Ok(());
            }
            self.pending_status = None;
        }
        if let Some(status) = self.pending_activation {
            if !send(&channel.socket, &status.encode(), None)? {
                self.metrics.writer_stop(WriterStop::SendBlocked);
                return Ok(());
            }
            self.pending_activation = None;
        }
        let started = Instant::now();
        let mut work = 0;
        let mut stop = None;
        let mut progress = false;
        // Oldest preparation/publication first, preserving paint/publication order.
        for _ in 0..2 {
            let Some(index) = self
                .slots
                .iter()
                .enumerate()
                .filter_map(|(i, s)| match s {
                    Slot::Preparing { notice, .. } | Slot::Ready { notice, .. } => {
                        Some((i, notice.serial))
                    }
                    _ => None,
                })
                .min_by_key(|(_, serial)| *serial)
                .map(|(i, _)| i)
            else {
                stop = Some(if progress {
                    WriterStop::Progress
                } else if self.has_credit() {
                    WriterStop::Idle
                } else {
                    WriterStop::Credit
                });
                break;
            };
            if let Slot::Preparing {
                file,
                pixels,
                offset,
                notice,
            } = &mut self.slots[index]
            {
                while *offset < notice.bytes as usize
                    && work < WORK_BYTES
                    && started.elapsed() < WORK_TIME
                {
                    let (source, count) =
                        notice
                            .rect
                            .span(*offset, notice.width, CHUNK.min(WORK_BYTES - work));
                    let end = source + count;
                    let measured = self.metrics.start_io();
                    let result = io::pwrite(&*file, &pixels[source..end], *offset as u64);
                    self.metrics
                        .io(measured, result.as_ref().copied().unwrap_or(0));
                    match result {
                        Ok(0) => {
                            return Err(WebError::Limit("zero progress writing immutable frame"));
                        }
                        Ok(count) => {
                            *offset += count;
                            work += count;
                            progress = true;
                        }
                        Err(io::Errno::INTR) => {
                            stop = Some(WriterStop::Interrupted);
                            break;
                        }
                        Err(e) => return Err(std::io::Error::from(e).into()),
                    }
                }
                if *offset < notice.bytes as usize {
                    stop.get_or_insert(if work >= WORK_BYTES {
                        WriterStop::Bytes
                    } else {
                        WriterStop::Time
                    });
                    break;
                }
                fs::fcntl_add_seals(&*file, SEALS).map_err(std::io::Error::from)?;
                let old = std::mem::replace(&mut self.slots[index], Slot::Reserved);
                if let Slot::Preparing {
                    notice,
                    file,
                    pixels,
                    ..
                } = old
                {
                    self.recycled.push(Pixels::Cpu(pixels));
                    self.slots[index] = Slot::Ready {
                        notice,
                        file: Some(file),
                    };
                }
            }
            if let Slot::Ready { notice, file } = &self.slots[index] {
                if !notice.full
                    && !self.published.is_some_and(|id| {
                        id.epoch == notice.epoch
                            && id.generation == notice.generation
                            && id.sequence == notice.base_sequence
                            && id.width == notice.width
                            && id.height == notice.height
                            && id.document == notice.document
                            && id.properties == notice.properties
                    })
                {
                    return Err(WebError::Limit("damage publication predecessor not sent"));
                }
                if !send(&channel.socket, &notice.encode(false), file.as_ref())? {
                    stop = Some(WriterStop::SendBlocked);
                    break;
                }
                progress = true;
                let old = std::mem::replace(&mut self.slots[index], Slot::Reserved);
                if let Slot::Ready { notice, file } = old {
                    self.published = Some(CanvasId {
                        epoch: notice.epoch,
                        generation: notice.generation,
                        sequence: notice.sequence,
                        width: notice.width,
                        height: notice.height,
                        document: notice.document,
                        properties: notice.properties,
                    });
                    self.published_patch_base = notice.activation == 0 && notice.gpu.is_none();
                    self.metrics.frame(notice.full);
                    self.slots[index] = Slot::InFlight {
                        notice,
                        _file: file,
                    };
                }
            }
            if work >= WORK_BYTES || started.elapsed() >= WORK_TIME {
                stop = Some(if work >= WORK_BYTES {
                    WriterStop::Bytes
                } else {
                    WriterStop::Time
                });
                break;
            }
        }
        self.metrics.writer_stop(stop.unwrap_or(if progress {
            WriterStop::Progress
        } else {
            WriterStop::Idle
        }));
        Ok(())
    }
}
/// Whether a frame channel I/O error means the helper closed its end: the one
/// classification of a disconnect, for reading and for writing ACKs.
pub(crate) fn transport_disconnected(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
    )
}

/// Host end of the instance's frame channel: owns the socket, reads every
/// ready record and files it into the inbox of the view it addresses.
#[derive(Debug)]
pub(crate) struct FrameChannel {
    socket: File,
    /// The helper closed its end; every record before the close was read.
    closed: bool,
}
impl FrameChannel {
    pub(crate) fn new(socket: File) -> Self {
        Self {
            socket,
            closed: false,
        }
    }
    /// Records wait in the socket that no drain has read yet.
    pub(crate) fn unread(&self) -> bool {
        !self.closed && io::ioctl_fionread(&self.socket).is_ok_and(|bytes| bytes > 0)
    }
    /// Reads the ready records into the inboxes of the `open` views (at most
    /// [`crate::cef_ipc::MAX_VIEWS`]). A record for an issued view that is no
    /// longer open (numbered up to `issued`) is dropped with its memfd: the
    /// helper wrote it before it learned of the closing. A record for a view
    /// never issued is a protocol violation, as is a view inbox overflowing
    /// its credits.
    pub(crate) fn drain<'a>(
        &mut self,
        open: impl IntoIterator<Item = &'a mut FrameReceiver>,
        issued: CefViewId,
    ) -> Result<(), WebError> {
        let mut receivers: [Option<&mut FrameReceiver>; crate::cef_ipc::MAX_VIEWS] =
            Default::default();
        for (slot, receiver) in receivers.iter_mut().zip(open) {
            *slot = Some(receiver);
        }
        for _ in 0..DRAIN_PACKETS {
            if self.closed {
                break;
            }
            let packet = match receive(&self.socket, true) {
                Ok(Some(packet)) => packet,
                Ok(None) => break,
                Err(WebError::Io(error)) if transport_disconnected(&error) => {
                    self.closed = true;
                    break;
                }
                Err(error) => return Err(error),
            };
            let record = Record::decode(packet)?;
            let view = record.view();
            if view > issued {
                return Err(WebError::Limit("frame record for an unissued view"));
            }
            if let Some(receiver) = receivers
                .iter_mut()
                .flatten()
                .find(|receiver| receiver.view == view)
            {
                receiver.inbox.push(record)?;
            }
        }
        Ok(())
    }
    fn send_ack(&self, notice: Notice) -> Result<bool, WebError> {
        send(&self.socket, &notice.encode(true), None)
    }
}

/// Records of one view the channel read and the view has not yet polled:
/// at most two frames (its credits) and, after the last of them, document and
/// activation records coalesced the way the sender coalesces unsent ones.
#[derive(Debug, Default)]
struct Inbox {
    records: std::collections::VecDeque<Record>,
    frames: usize,
}
impl Inbox {
    fn push(&mut self, record: Record) -> Result<(), WebError> {
        match &record {
            Record::Frame(..) => {
                if self.frames == 2 {
                    return Err(WebError::Limit("frame credit exceeded"));
                }
                self.frames += 1;
            }
            Record::Document(next) => {
                // A document record replaces every record after the last frame;
                // a document record there is the first of them.
                let tail = self
                    .records
                    .iter()
                    .rposition(|record| matches!(record, Record::Frame(..)))
                    .map_or(0, |frame| frame + 1);
                if let Some(Record::Document(old)) = self.records.get(tail)
                    && old.regressed_by(*next)
                {
                    return Err(WebError::Limit("stale CEF document Pending record"));
                }
                self.records.truncate(tail);
            }
            Record::Activation(next) => {
                // An activation record replaces the activation record after the
                // last frame and belongs to the document record before it.
                if let Some(Record::Activation(old)) = self.records.back() {
                    if old.document != next.document || next.floor < old.floor {
                        return Err(WebError::Limit(
                            "activation Pending identity/cutoff mismatch",
                        ));
                    }
                    self.records.pop_back();
                }
                if let Some(Record::Document(document)) = self.records.back()
                    && *document != next.document
                {
                    return Err(WebError::Limit(
                        "activation Pending identity/cutoff mismatch",
                    ));
                }
            }
        }
        self.records.push_back(record);
        Ok(())
    }
    fn pop(&mut self) -> Option<Record> {
        let record = self.records.pop_front()?;
        if matches!(record, Record::Frame(..)) {
            self.frames -= 1;
        }
        Some(record)
    }
    fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

#[derive(Debug)]
struct Copying {
    notice: Notice,
    file: File,
    pixels: Vec<u8>,
    offset: usize,
}
/// Reception state of one view: its inbox, the frame being copied, the ACK
/// owed, the canvas and its lease, and the observed document and activation.
#[derive(Debug)]
pub(crate) struct FrameReceiver {
    inbox: Inbox,
    epoch: u64,
    last_serial: u64,
    last_sequence: u64,
    copying: Option<Copying>,
    ack: Option<Notice>,
    canvas: Option<Vec<u8>>,
    base: Option<CanvasId>,
    lent: Option<CanvasId>,
    lent_gpu: Option<Notice>,
    /// The instance's slot tables on the GPU frame path; this view uses its own.
    gpu_slots: Option<Arc<Mutex<ViewSlotTables>>>,
    /// Last paint the consumer marked uploaded, and every canvas change since it.
    /// Upload damage is a conservative union of all copied notices, including
    /// paints recycled without upload.
    uploaded: Option<CanvasId>,
    dirty: Damage,
    lease_state: Arc<AtomicU8>,
    metrics: crate::cef_metrics::IoMetrics,
    instance: CefInstanceId,
    view: CefViewId,
    document: crate::cef_identity::ObservedDocument,
    activation: crate::cef_activation::ObservedActivation,
}
impl FrameReceiver {
    #[cfg(test)]
    pub(crate) fn new(epoch: u64) -> Self {
        Self::with_identity(epoch, CefInstanceId::fresh().unwrap(), CefViewId::FIRST, 1)
    }
    pub(crate) fn with_identity(
        epoch: u64,
        instance: CefInstanceId,
        view: CefViewId,
        generation: u64,
    ) -> Self {
        Self {
            inbox: Inbox::default(),
            epoch,
            instance,
            view,
            document: crate::cef_identity::ObservedDocument::new(CefFrameIdentity::new(
                instance, view, epoch, generation, 0, 0,
            )),
            activation: crate::cef_activation::ObservedActivation::new(),
            last_serial: 0,
            last_sequence: 0,
            copying: None,
            ack: None,
            canvas: None,
            base: None,
            lent: None,
            lent_gpu: None,
            gpu_slots: None,
            uploaded: None,
            dirty: Damage::Full,
            lease_state: Arc::new(AtomicU8::new(0)),
            metrics: crate::cef_metrics::IoMetrics::new("pread", crate::cef_metrics::enabled()),
        }
    }
    /// Receives GPU paints copied into this view's table among `tables`.
    pub(crate) fn allow_gpu(&mut self, tables: Arc<Mutex<ViewSlotTables>>) {
        self.gpu_slots = Some(tables);
    }
    /// Runs `use_table` on this view's slot table on the GPU frame path.
    fn gpu_table<R>(&self, use_table: impl FnOnce(&mut SlotTable) -> R) -> Option<R> {
        let mut tables = self
            .gpu_slots
            .as_ref()?
            .lock()
            .expect("GPU frame slot table mutex poisoned");
        let table = tables
            .table(self.view)
            .expect("an open view's slot table lives until its view-closed status, after its receiver is gone");
        Some(use_table(table))
    }
    pub(crate) fn resize_gpu(&mut self, generation: u64, extent: [u32; 2]) {
        self.gpu_table(|table| table.resize(generation, extent));
    }
    pub(crate) fn disable_gpu(&mut self) {
        self.gpu_slots = None;
        if self.ack.is_some_and(|notice| notice.gpu.is_some()) {
            self.ack = None;
        }
    }
    pub(crate) fn append_trace_snapshot(&self, output: &mut String) {
        self.metrics.append_host_snapshot(output);
    }
    #[cfg(test)]
    pub(crate) fn force_host_report(&mut self) {
        self.metrics.force_host_report();
    }
    pub(crate) fn document_state(&self) -> CefDocumentState {
        self.document.state()
    }
    pub(crate) fn activation_state(&self) -> crate::CefActivationState {
        self.activation.state()
    }
    pub(crate) fn recycle(
        &mut self,
        channel: &FrameChannel,
        paint: OwnedPaint,
    ) -> Result<(), WebError> {
        let (storage, lease) = paint.pixels.take_lease();
        let lease = lease.ok_or(WebError::Limit(
            "unleased diagnostic paint cannot be recycled",
        ))?;
        if !Arc::ptr_eq(&lease.state, &self.lease_state)
            || self.lent != Some(lease.id)
            || self.lease_state.load(Ordering::Acquire) != 1
        {
            lease.state.store(2, Ordering::Release);
            return Err(WebError::Limit(
                "paint canvas lease owner/epoch/base mismatch",
            ));
        }
        // Without GPU frames the next CPU frame reuses the canvas. Among GPU frames
        // only one that later patches build on does; a capture gives its memory back.
        if let PaintStorage::Cpu(bytes) = storage
            && (lease.patch_base || self.gpu_slots.is_none())
        {
            self.canvas = Some(bytes);
        }
        self.base = lease.patch_base.then_some(lease.id);
        if lease.uploaded {
            self.uploaded = Some(lease.id);
            self.dirty = Damage::Empty;
        }
        self.lent = None;
        self.lease_state.store(0, Ordering::Release);
        if let Some(notice) = self.lent_gpu.take()
            && let Some(gpu) = notice.gpu
            && self.gpu_table(|table| table.recycle(gpu.slot)).is_some()
        {
            self.ack = Some(notice);
            self.flush_ack(channel)?;
        }
        Ok(())
    }
    /// The consumer holds a paint of this view it has not returned.
    pub(crate) fn lends_paint(&self) -> bool {
        self.lent.is_some()
    }
    /// A record of this view waits in its inbox or a paint is being copied.
    /// Records of other views and records the channel has not read yet do not count.
    pub(crate) fn update_waiting(&self) -> bool {
        self.copying.is_some() || !self.inbox.is_empty()
    }
    pub(crate) fn needs_service(&self) -> bool {
        if self.lent.is_some() {
            return self.lease_state.load(Ordering::Acquire) == 2
                || self.ack.is_some()
                || self.update_waiting();
        }
        self.update_waiting() || self.ack.is_some()
    }
    /// The channel closed and this view has read every record sent before.
    pub(crate) fn transport_eof(&self, channel: &FrameChannel) -> bool {
        channel.closed && self.inbox.is_empty()
    }
    fn flush_ack(&mut self, channel: &FrameChannel) -> Result<bool, WebError> {
        if let Some(notice) = self.ack {
            let send_ack = || channel.send_ack(notice);
            let sent = match notice.gpu {
                Some(gpu) if self.gpu_slots.is_some() => self
                    .gpu_table(|table| table.ack(gpu.slot, send_ack))
                    .expect("this arm has the slot tables")?,
                _ => send_ack()?,
            };
            if !sent {
                return Ok(false);
            }
            self.ack = None;
        }
        Ok(true)
    }
    /// Takes this view's records from its inbox, which the channel fills.
    pub(crate) fn poll(
        &mut self,
        channel: &FrameChannel,
        generation: u64,
        physical: [u32; 2],
    ) -> Result<Option<OwnedPaint>, WebError> {
        self.metrics.service();
        if !self.flush_ack(channel)? {
            return Ok(None);
        }
        if self.lent.is_some() {
            // The single canvas lease also gates ordered control observation.
            // Caller must return it on update_waiting before servicing a queued
            // Pending. Records wait in the explicit inbox, bounded by two
            // frames; no second mutable canvas is retained.
            return if self.lease_state.load(Ordering::Acquire) == 2 {
                Err(WebError::Limit(
                    "paint canvas lease abandoned without recycle",
                ))
            } else if self.transport_eof(channel) {
                Err(frame_eof())
            } else {
                Ok(None)
            };
        }
        let started = Instant::now();
        let mut work = 0;
        for _ in 0..2 {
            if self.copying.is_none() {
                let Some(record) = self.inbox.pop() else {
                    return if channel.closed {
                        Err(frame_eof())
                    } else {
                        Ok(None)
                    };
                };
                let (notice, file) = match record {
                    Record::Frame(notice, file) => (notice, file),
                    Record::Document(pending) => {
                        if pending.epoch != self.epoch {
                            return Err(WebError::Limit("CEF document epoch mismatch"));
                        }
                        self.document.pending(CefFrameIdentity::new(
                            self.instance,
                            self.view,
                            pending.epoch,
                            pending.generation,
                            pending.document,
                            pending.properties,
                        ))?;
                        self.activation.document(self.document.state().identity());
                        self.base = None;
                        continue;
                    }
                    Record::Activation(pending) => {
                        if pending.document.epoch != self.epoch {
                            return Err(WebError::Limit("activation epoch mismatch"));
                        }
                        self.activation.pending(
                            CefFrameIdentity::new(
                                self.instance,
                                self.view,
                                pending.document.epoch,
                                pending.document.generation,
                                pending.document.document,
                                pending.document.properties,
                            ),
                            pending.floor,
                        )?;
                        continue;
                    }
                };
                if notice.epoch != self.epoch
                    || notice.serial <= self.last_serial
                    || notice.sequence <= self.last_sequence
                {
                    return Err(WebError::Limit(
                        "stale immutable frame epoch/publication/sequence",
                    ));
                }
                if notice.generation > generation {
                    return Err(WebError::Limit(
                        "immutable frame has a future viewport generation",
                    ));
                }
                self.last_serial = notice.serial;
                self.last_sequence = notice.sequence;
                if let Some(file) = &file {
                    validate_file(file, notice.bytes as usize)?;
                } else {
                    let gpu = notice
                        .gpu
                        .ok_or(WebError::Limit("unexpected GPU frame publication"))?;
                    self.gpu_table(|table| {
                        table.accept_notice(
                            gpu.slot,
                            SlotFrame {
                                generation: notice.generation,
                                extent: [notice.width, notice.height],
                                sequence: gpu.copy_sequence,
                            },
                        )
                    })
                    .ok_or(WebError::Limit("unexpected GPU frame publication"))??;
                }
                if notice.generation < generation {
                    self.ack = Some(notice);
                    drop(file);
                    if !self.flush_ack(channel)? {
                        return Ok(None);
                    }
                    continue;
                }
                if [notice.width, notice.height] != physical {
                    return Err(WebError::Limit(
                        "immutable frame physical viewport mismatch",
                    ));
                }
                let identity = CefFrameIdentity::new(
                    self.instance,
                    self.view,
                    notice.epoch,
                    notice.generation,
                    notice.document,
                    notice.properties,
                );
                if identity != self.document.state().identity() {
                    return Err(WebError::Limit(
                        "paint does not match observed CEF document",
                    ));
                }
                if notice.activation != 0 && !self.activation.accepts(identity, notice.sequence) {
                    self.ack = Some(notice);
                    drop(file);
                    if !self.flush_ack(channel)? {
                        return Ok(None);
                    }
                    continue;
                }
                // Validate the exact dependency BEFORE taking/mutating the accepted canvas.
                if !notice.full
                    && !self.base.is_some_and(|id| {
                        id.epoch == notice.epoch
                            && id.generation == notice.generation
                            && id.sequence == notice.base_sequence
                            && id.width == notice.width
                            && id.height == notice.height
                            && id.document == notice.document
                            && id.properties == notice.properties
                    })
                {
                    return Err(WebError::Limit("orphan immutable damage base"));
                }
                let Some(file) = file else {
                    self.base = None;
                    // Only captures use the CPU canvas from here on.
                    self.canvas = None;
                    let gpu = notice
                        .gpu
                        .ok_or(WebError::Limit("missing GPU publication slot"))?;
                    let pixels = PaintStorage::Gpu(crate::GpuSlot {
                        view: self.view,
                        index: gpu.slot,
                        extent: [notice.width, notice.height],
                    });
                    let paint = self.finish(notice, pixels)?;
                    self.lent_gpu = Some(notice);
                    return Ok(Some(paint));
                };
                // Allocate only after bounded header, immutable seals and exact file size.
                self.copying = Some(Copying {
                    notice,
                    file,
                    pixels: match self.canvas.take() {
                        Some(mut bytes) => {
                            if notice.full {
                                let required = frame_bytes(notice.width, notice.height)?;
                                // A full frame overwrites every canvas byte before publication.
                                bytes.truncate(required);
                                if bytes.capacity() < required {
                                    bytes.reserve_exact(required - bytes.len());
                                }
                            }
                            bytes
                        }
                        None if notice.full => {
                            Vec::with_capacity(frame_bytes(notice.width, notice.height)?)
                        }
                        None => return Err(WebError::Limit("damage canvas unavailable")),
                    },
                    offset: 0,
                });
            }
            let copy = self
                .copying
                .as_mut()
                .ok_or(WebError::Limit("missing immutable frame cursor"))?;
            if copy.notice.generation > generation {
                return Err(WebError::Limit(
                    "immutable frame has a future viewport generation",
                ));
            }
            if copy.notice.generation < generation {
                let old = self
                    .copying
                    .take()
                    .ok_or(WebError::Limit("missing old frame cursor"))?;
                self.ack = Some(old.notice);
                self.base = None;
                self.canvas = Some(old.pixels);
                drop(old.file);
                if !self.flush_ack(channel)? {
                    return Ok(None);
                }
                continue;
            }
            while copy.offset < copy.notice.bytes as usize
                && work < WORK_BYTES
                && started.elapsed() < WORK_TIME
            {
                let (destination, count) = copy.notice.rect.span(
                    copy.offset,
                    copy.notice.width,
                    CHUNK.min(WORK_BYTES - work),
                );
                let end = destination + count;
                if copy.pixels.len() < end {
                    copy.pixels.resize(end, 0);
                }
                let measured = self.metrics.start_io();
                let result = io::pread(
                    &copy.file,
                    &mut copy.pixels[destination..end],
                    copy.offset as u64,
                );
                self.metrics
                    .io(measured, result.as_ref().copied().unwrap_or(0));
                match result {
                    Ok(0) => return Err(WebError::Limit("truncated sealed immutable frame")),
                    Ok(count) => {
                        copy.offset += count;
                        work += count;
                    }
                    Err(io::Errno::INTR) => return Ok(None),
                    Err(e) => return Err(std::io::Error::from(e).into()),
                }
            }
            if copy.offset < copy.notice.bytes as usize {
                return Ok(None);
            }
            let copy = self
                .copying
                .take()
                .ok_or(WebError::Limit("missing completed frame cursor"))?;
            self.ack = Some(copy.notice);
            drop(copy.file);
            self.flush_ack(channel)?;
            return self
                .finish(copy.notice, PaintStorage::Cpu(copy.pixels))
                .map(Some);
        }
        Ok(None)
    }

    fn finish(&mut self, n: Notice, storage: PaintStorage) -> Result<OwnedPaint, WebError> {
        let id = CanvasId {
            epoch: n.epoch,
            generation: n.generation,
            sequence: n.sequence,
            width: n.width,
            height: n.height,
            document: n.document,
            properties: n.properties,
        };
        let identity = CefFrameIdentity::new(
            self.instance,
            self.view,
            n.epoch,
            n.generation,
            n.document,
            n.properties,
        );
        self.document
            .copied(identity, n.sequence, n.ready_barrier)?;
        let receipt = if n.activation == 0 {
            None
        } else {
            if !matches!(self.document.state(), CefDocumentState::Ready { identity: current, .. } if current == identity)
            {
                return Err(WebError::Limit(
                    "activation qualifier before document Ready",
                ));
            }
            self.activation.copied(identity, n.sequence, n.activation)?
        };
        self.dirty.add(if n.full {
            Damage::Full
        } else {
            Damage::Rect(n.rect)
        });
        let damage = match (self.uploaded, self.dirty) {
            (Some(base), Damage::Rect(rect)) if base.same_canvas(id) => {
                let compact = |value: u32| u16::try_from(value).ok();
                match (
                    std::num::NonZeroU64::new(base.sequence),
                    compact(rect.x),
                    compact(rect.y),
                    compact(rect.width),
                    compact(rect.height),
                ) {
                    (Some(base), Some(x), Some(y), Some(width), Some(height)) => {
                        Some((base, [x, y, width, height]))
                    }
                    // Unrepresentable compact damage stays conservative.
                    _ => None,
                }
            }
            _ => None,
        };
        let mut pixels = PaintPixels::leased(storage, Arc::clone(&self.lease_state), id, identity);
        if let Some(lease) = pixels.lease.as_mut() {
            lease.activation = receipt.is_some();
            lease.patch_base = n.activation == 0 && n.gpu.is_none();
            lease.damage = damage;
        }
        self.lent = Some(id);
        self.lease_state.store(1, Ordering::Release);
        self.metrics.frame(n.full);
        Ok(OwnedPaint {
            width: n.width,
            height: n.height,
            stride: n.gpu.map_or(n.width as usize * 4, |_| 0),
            pixels,
            timestamp: Duration::from_nanos(n.nanos),
            sequence: n.sequence,
            generation: n.generation,
        })
    }
}

/// Test fixture: a helper channel end with the sender of its one view.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct OneViewSender {
    pub(crate) channel: PublishChannel,
    pub(crate) sender: FrameSender,
}
#[cfg(test)]
impl OneViewSender {
    pub(crate) fn new(socket: File, epoch: u64) -> Self {
        Self {
            channel: PublishChannel::new(socket),
            sender: FrameSender::new(CefViewId::FIRST, epoch),
        }
    }
    /// One helper turn: ACK dispatch, then this view's sending.
    pub(crate) fn tick(&mut self) -> Result<(), WebError> {
        let issued = self.sender.view;
        self.channel
            .dispatch_acks(&mut [&mut self.sender], issued)?;
        self.sender.tick(&self.channel)
    }
}
#[cfg(test)]
impl std::ops::Deref for OneViewSender {
    type Target = FrameSender;
    fn deref(&self) -> &FrameSender {
        &self.sender
    }
}
#[cfg(test)]
impl std::ops::DerefMut for OneViewSender {
    fn deref_mut(&mut self) -> &mut FrameSender {
        &mut self.sender
    }
}
/// Test fixture: a host channel end with the receiver of its one view; every
/// query first drains the channel, as each instance service does.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct OneViewReceiver {
    pub(crate) channel: FrameChannel,
    pub(crate) receiver: FrameReceiver,
}
#[cfg(test)]
impl OneViewReceiver {
    pub(crate) fn new(socket: File, epoch: u64) -> Self {
        Self {
            channel: FrameChannel::new(socket),
            receiver: FrameReceiver::new(epoch),
        }
    }
    pub(crate) fn with_identity(
        socket: File,
        epoch: u64,
        instance: CefInstanceId,
        view: CefViewId,
        generation: u64,
    ) -> Self {
        Self {
            channel: FrameChannel::new(socket),
            receiver: FrameReceiver::with_identity(epoch, instance, view, generation),
        }
    }
    pub(crate) fn drain(&mut self) -> Result<(), WebError> {
        let issued = self.receiver.view;
        self.channel.drain([&mut self.receiver], issued)
    }
    pub(crate) fn poll(
        &mut self,
        generation: u64,
        physical: [u32; 2],
    ) -> Result<Option<OwnedPaint>, WebError> {
        self.drain()?;
        self.receiver.poll(&self.channel, generation, physical)
    }
    pub(crate) fn recycle(&mut self, paint: OwnedPaint) -> Result<(), WebError> {
        self.receiver.recycle(&self.channel, paint)
    }
    pub(crate) fn update_waiting(&mut self) -> bool {
        self.drain().expect("test channel drains");
        self.receiver.update_waiting()
    }
    pub(crate) fn needs_service(&mut self) -> bool {
        self.drain().expect("test channel drains");
        self.receiver.needs_service()
    }
}
#[cfg(test)]
impl std::ops::Deref for OneViewReceiver {
    type Target = FrameReceiver;
    fn deref(&self) -> &FrameReceiver {
        &self.receiver
    }
}
#[cfg(test)]
impl std::ops::DerefMut for OneViewReceiver {
    fn deref_mut(&mut self) -> &mut FrameReceiver {
        &mut self.receiver
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cef_ipc::PaintDamage;

    fn test_file(bytes: u64, seals: fs::SealFlags) -> File {
        let file: File = fs::memfd_create(
            c"frame-boundary-test",
            fs::MemfdFlags::CLOEXEC | fs::MemfdFlags::ALLOW_SEALING,
        )
        .unwrap()
        .into();
        fs::ftruncate(&file, bytes).unwrap();
        fs::fcntl_add_seals(&file, seals).unwrap();
        file
    }

    fn notice() -> Notice {
        Notice {
            view: CefViewId::FIRST,
            epoch: 0,
            serial: 1,
            generation: 1,
            sequence: 1,
            nanos: 0,
            width: 1,
            height: 1,
            slot: 0,
            bytes: 4,
            base_sequence: 0,
            rect: Rect::full(1, 1),
            full: true,
            document: 1,
            properties: 0,
            ready_barrier: false,
            activation: 0,
            gpu: None,
        }
    }

    fn raw_packet(socket: &File, bytes: &[u8], files: &[&File]) {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(16))];
        let mut control = net::SendAncillaryBuffer::new(&mut space);
        let borrowed: Vec<_> = files.iter().map(AsFd::as_fd).collect();
        if !borrowed.is_empty() {
            assert!(control.push(net::SendAncillaryMessage::ScmRights(&borrowed)));
        }
        assert_eq!(
            net::sendmsg(
                socket,
                &[IoSlice::new(bytes)],
                &mut control,
                net::SendFlags::DONTWAIT | net::SendFlags::NOSIGNAL,
            )
            .unwrap(),
            bytes.len()
        );
    }

    fn file_identity(file: &File) -> (u64, u64) {
        let stat = fs::fstat(file).unwrap();
        (stat.st_dev, stat.st_ino)
    }

    #[test]
    fn exact_packet_receives_cloexec_and_preserves_immutable_file_identity() {
        let (host, helper) = pair().unwrap();
        let file = test_file(4, SEALS);
        // SCM_RIGHTS does not inherit the sender's descriptor flags.
        io::fcntl_setfd(&file, io::FdFlags::empty()).unwrap();
        assert!(send(&helper, &notice().encode(false), Some(&file)).unwrap());
        let (bytes, received) = receive(&host, true).unwrap().unwrap();
        assert_eq!(bytes, notice().encode(false));
        let received = received.unwrap();
        assert_eq!(file_identity(&received), file_identity(&file));
        validate_file(&received, 4).unwrap();
        assert_eq!(io::pwrite(&received, &[1], 0), Err(io::Errno::PERM));
        assert_eq!(fs::ftruncate(&received, 8), Err(io::Errno::PERM));
        assert!(receive(&host, true).unwrap().is_none());
        assert_eq!(fs::fstat(&file).unwrap().st_size, 4);
    }

    #[test]
    fn gpu_notice_leases_slot_until_recycle_and_resets_cpu_damage_base() {
        use crate::cef_gpu_frames::{
            self, CopyOutcome, CopyWorker, GpuFrame, GpuFrameError, GpuFrameSink, Request,
        };

        struct Sink;
        impl GpuFrameSink for Sink {
            fn copy_in(
                &self,
                _: CefViewId,
                _: usize,
                _: GpuFrame<'_>,
            ) -> Result<(), GpuFrameError> {
                Ok(())
            }
            fn release_view(&self, _: CefViewId) {}
            fn forget_sources(&self, _: CefViewId) {}
        }

        const SLOT: u32 = cef_gpu_frames::SLOTS - 1;
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 0);
        let mut receiver = OneViewReceiver::new(host, 0);
        let slots = Arc::new(Mutex::new(ViewSlotTables::launched(1, [2, 2])));
        receiver.allow_gpu(Arc::clone(&slots));
        let (host, helper) = pair().unwrap();
        let _worker = CopyWorker::start(host, Arc::new(Sink), slots).unwrap();
        let source = File::open("/dev/null").unwrap();
        let request = Request {
            view: CefViewId::FIRST,
            slot: SLOT,
            extent: [2, 2],
            stride: 8,
            offset: 0,
            plane_count: 1,
            format: cef_gpu_frames::BGRA_8888,
            modifier: 0,
            generation: 1,
            sequence: 1,
        };
        assert_eq!(
            cef_gpu_frames::copy(&helper, request, source.as_fd()).unwrap(),
            CopyOutcome::Copied
        );
        let mut gpu = header(2, 2, 2, 1);
        gpu.payload = 0;
        sender
            .begin_view_damage(
                gpu,
                Pixels::Gpu(GpuPaint {
                    slot: SLOT,
                    copy_sequence: 1,
                }),
                Damage::Full,
                1,
                0,
                true,
            )
            .unwrap();
        sender.tick().unwrap();
        let mut paint = receiver.poll(1, [2, 2]).unwrap().unwrap();
        assert_eq!(
            paint.gpu_slot(),
            Some(crate::GpuSlot {
                view: CefViewId::FIRST,
                index: SLOT,
                extent: [2, 2]
            })
        );
        assert_eq!(paint.pixels.gpu_slot(), paint.gpu_slot());
        assert!(paint.pixels.is_empty());
        assert_eq!(paint.stride, 0);
        assert_eq!(paint.damage(), PaintDamage::Full);
        assert!(matches!(
            receiver.document_state(),
            CefDocumentState::Ready { .. }
        ));
        paint.mark_uploaded();
        sender.tick().unwrap();
        assert!(sender.take_recycled().is_none());
        receiver.recycle(paint).unwrap();
        sender.tick().unwrap();
        assert!(matches!(
            sender.take_recycled(),
            Some(Pixels::Gpu(GpuPaint {
                slot: SLOT,
                copy_sequence: 1
            }))
        ));
        assert_eq!(
            cef_gpu_frames::copy(
                &helper,
                Request {
                    sequence: 3,
                    ..request
                },
                source.as_fd()
            )
            .unwrap(),
            CopyOutcome::Copied,
        );

        let rect = Rect {
            x: 1,
            y: 1,
            width: 1,
            height: 1,
        };
        sender
            .begin_damage(header(2, 2, 4, 1), vec![7; 16], Damage::Rect(rect))
            .unwrap();
        finish_activation_publication(&mut sender);
        let cpu = complete(&mut receiver, 1, [2, 2]);
        assert_eq!(cpu.gpu_slot(), None);
        assert_eq!(cpu.damage(), PaintDamage::Full);
        assert_eq!(cpu.stride, 8);
        assert_eq!(cpu.pixels.as_ref(), &[7; 16]);
        receiver.recycle(cpu).unwrap();
    }

    #[test]
    fn gpu_notice_requires_an_exact_unconsumed_copy_token() {
        let gpu_notice = Notice {
            bytes: 0,
            ready_barrier: true,
            gpu: Some(GpuPaint {
                slot: 0,
                copy_sequence: 1,
            }),
            ..notice()
        };
        let pending = DocumentPending {
            view: CefViewId::FIRST,
            epoch: 0,
            generation: 1,
            document: 1,
            properties: 0,
        };
        for (copied, generation, notice_generation, copy_sequence, extent, expected) in [
            (
                false,
                1,
                1,
                1,
                [1, 1],
                "GPU publication does not match a completed copy",
            ),
            (
                true,
                1,
                1,
                2,
                [1, 1],
                "GPU publication does not match a completed copy",
            ),
            (
                true,
                1,
                1,
                1,
                [1, 2],
                "GPU publication does not match a completed copy",
            ),
            (
                true,
                2,
                2,
                1,
                [1, 1],
                "GPU publication does not match a completed copy",
            ),
        ] {
            let (host, helper) = pair().unwrap();
            let mut receiver = OneViewReceiver::new(host, 0);
            let mut slots = ViewSlotTables::launched(1, [1, 1]);
            if copied {
                slots.record_fixture_copy(0, [1, 1]);
            }
            receiver.allow_gpu(Arc::new(Mutex::new(slots)));
            receiver.resize_gpu(generation, [1, 1]);
            raw_packet(
                &helper,
                &DocumentPending {
                    generation,
                    ..pending
                }
                .encode(),
                &[],
            );
            let invalid = Notice {
                generation: notice_generation,
                sequence: 2,
                width: extent[0],
                height: extent[1],
                rect: Rect::full(extent[0], extent[1]),
                gpu: Some(GpuPaint {
                    slot: 0,
                    copy_sequence,
                }),
                ..gpu_notice
            };
            raw_packet(&helper, &invalid.encode(false), &[]);
            let error = receiver.poll(generation, [1, 1]).unwrap_err();
            assert!(matches!(error, WebError::Limit(message) if message == expected));
            assert!(matches!(
                receiver.document_state(),
                CefDocumentState::Pending(_)
            ));
        }

        let (host, helper) = pair().unwrap();
        let mut receiver = OneViewReceiver::new(host, 0);
        let mut slots = ViewSlotTables::launched(1, [1, 1]);
        slots.record_fixture_copy(0, [1, 1]);
        receiver.allow_gpu(Arc::new(Mutex::new(slots)));
        raw_packet(&helper, &pending.encode(), &[]);
        raw_packet(&helper, &gpu_notice.encode(false), &[]);
        let paint = receiver.poll(1, [1, 1]).unwrap().unwrap();
        assert!(paint.gpu_slot().is_some());
        assert!(matches!(
            receiver.document_state(),
            CefDocumentState::Ready { .. }
        ));
        receiver.recycle(paint).unwrap();

        // New publication sequence and serial, but the copy token was consumed.
        let replay = Notice {
            serial: 2,
            sequence: 2,
            ..gpu_notice
        };
        raw_packet(&helper, &replay.encode(false), &[]);
        let error = receiver.poll(1, [1, 1]).unwrap_err();
        assert!(matches!(
            error,
            WebError::Limit("GPU publication does not match a completed copy")
        ));
    }

    #[test]
    fn future_generation_gpu_notice_does_not_consume_a_copy_token_or_ack() {
        let (host, helper) = pair().unwrap();
        let instance = CefInstanceId::fresh().unwrap();
        let mut receiver = OneViewReceiver::with_identity(host, 0, instance, CefViewId::FIRST, 0);
        let mut slots = ViewSlotTables::launched(1, [1, 1]);
        slots.record_fixture_copy(0, [1, 1]);
        let slots = Arc::new(Mutex::new(slots));
        receiver.allow_gpu(Arc::clone(&slots));
        let future = Notice {
            bytes: 0,
            gpu: Some(GpuPaint {
                slot: 0,
                copy_sequence: 1,
            }),
            ..notice()
        };
        raw_packet(&helper, &future.encode(false), &[]);

        assert!(matches!(
            receiver.poll(0, [1, 1]),
            Err(WebError::Limit(
                "immutable frame has a future viewport generation"
            ))
        ));
        assert!(receive(&helper, false).unwrap().is_none());
        slots
            .lock()
            .unwrap()
            .table(CefViewId::FIRST)
            .unwrap()
            .accept_notice(
                0,
                SlotFrame {
                    generation: 1,
                    extent: [1, 1],
                    sequence: 1,
                },
            )
            .unwrap();
    }

    #[test]
    fn resize_acks_old_gpu_notice_after_the_sink_replaces_its_textures() {
        use crate::cef_gpu_frames::{
            self, CopyOutcome, CopyWorker, GpuFrame, GpuFrameError, GpuFrameSink, Request,
        };

        struct Sink;
        impl GpuFrameSink for Sink {
            fn copy_in(
                &self,
                _: CefViewId,
                _: usize,
                _: GpuFrame<'_>,
            ) -> Result<(), GpuFrameError> {
                Ok(())
            }
            fn release_view(&self, _: CefViewId) {}
            fn forget_sources(&self, _: CefViewId) {}
        }

        let (host, helper) = pair().unwrap();
        let mut receiver = OneViewReceiver::new(host, 0);
        let slots = Arc::new(Mutex::new(ViewSlotTables::launched(1, [1, 1])));
        receiver.allow_gpu(Arc::clone(&slots));
        let (copy_host, copy_peer) = pair().unwrap();
        let _worker = CopyWorker::start(copy_host, Arc::new(Sink), slots).unwrap();
        let fd = File::open("/dev/null").unwrap();
        let old = Request {
            view: CefViewId::FIRST,
            slot: 0,
            extent: [1, 1],
            stride: 4,
            offset: 0,
            plane_count: 1,
            format: cef_gpu_frames::BGRA_8888,
            modifier: 0,
            generation: 1,
            sequence: 1,
        };
        assert_eq!(
            cef_gpu_frames::copy(&copy_peer, old, fd.as_fd()),
            Ok(CopyOutcome::Copied)
        );
        let old_notice = Notice {
            bytes: 0,
            ready_barrier: true,
            gpu: Some(GpuPaint {
                slot: old.slot,
                copy_sequence: old.sequence,
            }),
            ..notice()
        };
        raw_packet(&helper, &old_notice.encode(false), &[]);
        receiver.resize_gpu(2, [2, 1]);

        // The copy channel can reach the host before it drains the old Notice.
        let next = Request {
            view: CefViewId::FIRST,
            slot: 1,
            generation: 2,
            extent: [2, 1],
            stride: 8,
            sequence: 2,
            ..old
        };
        assert_eq!(
            cef_gpu_frames::copy(&copy_peer, next, fd.as_fd()),
            Ok(CopyOutcome::Copied)
        );
        assert!(receiver.poll(2, [2, 1]).unwrap().is_none());
        assert!(receiver.lent.is_none());
        let (ack, fd_in_ack) = receive(&helper, false).unwrap().unwrap();
        assert!(fd_in_ack.is_none());
        assert_eq!(Notice::decode(ack, true).unwrap(), old_notice);
        assert!(matches!(
            receiver.document_state(),
            CefDocumentState::Pending(_)
        ));

        let pending = DocumentPending {
            view: CefViewId::FIRST,
            epoch: 0,
            generation: 2,
            document: 1,
            properties: 0,
        };
        let next_notice = Notice {
            serial: 2,
            generation: 2,
            sequence: 2,
            width: 2,
            rect: Rect::full(2, 1),
            gpu: Some(GpuPaint {
                slot: next.slot,
                copy_sequence: next.sequence,
            }),
            ..old_notice
        };
        raw_packet(&helper, &pending.encode(), &[]);
        raw_packet(&helper, &next_notice.encode(false), &[]);
        let paint = receiver.poll(2, [2, 1]).unwrap().unwrap();
        assert_eq!(paint.generation, 2);
        assert_eq!(
            paint.gpu_slot(),
            Some(crate::GpuSlot {
                view: CefViewId::FIRST,
                index: 1,
                extent: [2, 1]
            })
        );
        assert!(matches!(
            receiver.document_state(),
            CefDocumentState::Ready { .. }
        ));
        receiver.recycle(paint).unwrap();
        let reuse = Request {
            view: CefViewId::FIRST,
            slot: old.slot,
            sequence: 3,
            ..next
        };
        assert_eq!(
            cef_gpu_frames::copy(&copy_peer, reuse, fd.as_fd()),
            Ok(CopyOutcome::Copied)
        );
    }

    #[test]
    fn validation_requires_regular_file_every_seal_and_cloexec() {
        let (socket, _peer) = pair().unwrap();
        assert!(validate_file(&socket, 4).is_err());
        let file = test_file(4, SEALS.difference(fs::SealFlags::SEAL));
        assert!(validate_file(&file, 4).is_err());
        fs::fcntl_add_seals(&file, fs::SealFlags::SEAL).unwrap();
        validate_file(&file, 4).unwrap();
        io::fcntl_setfd(&file, io::FdFlags::empty()).unwrap();
        assert!(validate_file(&file, 4).is_err());
        io::fcntl_setfd(&file, io::FdFlags::CLOEXEC).unwrap();
        validate_file(&file, 4).unwrap();
    }

    #[test]
    fn zero_packet_and_closed_peer_report_eof_but_short_packet_is_malformed() {
        let (host, helper) = pair().unwrap();
        raw_packet(&helper, &[], &[]);
        assert!(matches!(receive(&host, false), Err(WebError::Io(e))
            if e.kind() == std::io::ErrorKind::UnexpectedEof));
        raw_packet(&helper, &[0; NOTICE_BYTES - 1], &[]);
        assert!(matches!(receive(&host, false), Err(WebError::Limit(_))));
        drop(helper);
        assert!(matches!(receive(&host, false), Err(WebError::Io(e))
            if e.kind() == std::io::ErrorKind::UnexpectedEof));
    }

    #[test]
    fn backpressure_keeps_owned_file_and_retries_same_publication_once() {
        let (host, helper) = pair().unwrap();
        net::sockopt::set_socket_send_buffer_size(&helper, 4096).unwrap();
        let mut sender = OneViewSender::new(helper, 0);
        sender.document_pending(1, 1, 0).unwrap();
        sender.tick().unwrap();
        let (pending, fd) = receive(&host, true).unwrap().unwrap();
        assert!(fd.is_none());
        assert_eq!(DocumentPending::decode(pending).unwrap().document, 1);
        let filler = [0; NOTICE_BYTES];
        let queued = (0..4096)
            .find(|_| !send(&sender.channel.socket, &filler, None).unwrap())
            .expect("bounded local send queue must reach AGAIN");
        assert!(queued > 0);
        sender.begin(header(1, 1, 1, 1), vec![73; 4]).unwrap();
        let identity = match &sender.slots[0] {
            Slot::Preparing { file, .. } => file_identity(file),
            _ => panic!("new publication must own its file"),
        };
        for _ in 0..256 {
            sender.tick().unwrap();
            if matches!(sender.slots[0], Slot::Ready { .. }) {
                break;
            }
        }
        for _ in 0..3 {
            sender.tick().unwrap();
            let Slot::Ready {
                file: Some(file), ..
            } = &sender.slots[0]
            else {
                panic!("AGAIN must retain the unsent file");
            };
            assert_eq!(file_identity(file), identity);
            validate_file(file, 4).unwrap();
        }
        for _ in 0..queued {
            assert_eq!(receive(&host, false).unwrap().unwrap().0, filler);
        }
        assert!(receive(&host, false).unwrap().is_none());
        sender.tick().unwrap();
        let Slot::InFlight {
            notice,
            _file: Some(file),
        } = &sender.slots[0]
        else {
            panic!("drained queue must accept the pending publication");
        };
        assert_eq!(file_identity(file), identity);
        let expected = notice.encode(false);
        for _ in 0..3 {
            sender.tick().unwrap();
        }
        let (bytes, received) = receive(&host, true).unwrap().unwrap();
        assert_eq!(bytes, expected);
        assert_eq!(file_identity(&received.unwrap()), identity);
        assert!(receive(&host, true).unwrap().is_none(), "no duplicate send");
    }

    // /proc/self/fd is process-global. Re-execute only this test in a child so
    // concurrent Cargo tests cannot open or close descriptors during the census.
    #[test]
    fn descriptor_cleanup_isolated() {
        const CHILD: &str = "WLR_WEB_FRAME_FD_CENSUS_CHILD";
        if std::env::var_os(CHILD).is_some() {
            descriptor_cleanup_census();
            println!("isolated frame descriptor census passed");
            return;
        }
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cef_frames::tests::descriptor_cleanup_isolated",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("isolated descriptor census timed out");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("isolated frame descriptor census passed"),
            "isolated census failed: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn descriptor_cleanup_census() {
        let count = || std::fs::read_dir("/proc/self/fd").unwrap().count();
        let initial = count();
        {
            let (host, helper) = pair().unwrap();
            let file = test_file(4, SEALS);
            let baseline = count();
            // Short packet, TRUNC, CTRUNC, missing/extra/unexpected rights and
            // zero-data with rights all reject without retaining installed FDs.
            for (length, rights, want_fd) in [
                (NOTICE_BYTES - 1, 1, true),
                (NOTICE_BYTES + 1, 1, true),
                (NOTICE_BYTES, 16, true),
                (NOTICE_BYTES, 0, true),
                (NOTICE_BYTES, 2, true),
                (NOTICE_BYTES, 1, false),
                (0, 1, true),
            ] {
                raw_packet(&helper, &vec![0; length], &vec![&file; rights]);
                let result = receive(&host, want_fd);
                if length == 0 {
                    assert!(
                        matches!(result,Err(WebError::Io(e)) if e.kind()==std::io::ErrorKind::UnexpectedEof),
                        "zero-data FD packet"
                    );
                } else if length != NOTICE_BYTES || rights == 16 {
                    assert!(
                        matches!(
                            result,
                            Err(WebError::Limit(
                                "truncated immutable frame/ancillary packet"
                            ))
                        ),
                        "{length}B/{rights}FD must hit truncation guard"
                    );
                } else {
                    assert!(
                        matches!(
                            result,
                            Err(WebError::Limit(
                                "immutable frame requires exact descriptor count"
                            ))
                        ),
                        "{length}B/{rights}FD must hit descriptor-count guard"
                    );
                }
                assert_eq!(count(), baseline, "{length}B/{rights}FD leaked");
            }
            assert!(send(&helper, &notice().encode(false), Some(&file)).unwrap());
            let received = receive(&host, true).unwrap().unwrap();
            assert_eq!(count(), baseline + 1);
            drop(received);
            assert_eq!(count(), baseline);
            // A descriptor still queued in the kernel must close on socket drop.
            assert!(send(&helper, &notice().encode(false), Some(&file)).unwrap());
        }
        assert_eq!(count(), initial);
        for mode in 0..5 {
            let (host, helper) = pair().unwrap();
            let mut receiver = OneViewReceiver::new(host, 0);
            let file = test_file(
                if mode == 1 { 8 } else { 4 },
                if mode == 0 {
                    fs::SealFlags::empty()
                } else {
                    SEALS
                },
            );
            let mut bytes = notice().encode(false);
            if mode == 2 {
                bytes[0] = 0; // Decode fails after receive has installed its FD.
            }
            if mode == 3 {
                bytes[8] = 1; // Wrong session epoch.
            }
            let baseline = count();
            assert!(
                send(
                    &helper,
                    &bytes,
                    Some(if mode == 4 { &helper } else { &file }),
                )
                .unwrap()
            );
            assert!(receiver.poll(1, [1, 1]).is_err());
            assert_eq!(count(), baseline, "validation/decode mode {mode} leaked");
        }
        assert_eq!(count(), initial);
        {
            let (host, helper) = pair().unwrap();
            let mut sender = OneViewSender::new(helper, 0);
            let mut receiver = OneViewReceiver::new(host, 0);
            publish(&mut sender, header(2048, 1024, 1, 1), 1);
            let baseline = count();
            assert!(receiver.poll(1, [2048, 1024]).unwrap().is_none());
            assert!(receiver.copying.is_some());
            assert_eq!(count(), baseline + 1);
            drop(receiver); // Endpoint and the partial-copy File both close.
            assert_eq!(count(), baseline - 1);
            assert!(sender.tick().is_err());
        }
        assert_eq!(count(), initial, "terminal sender/drop leaked descriptors");
        {
            // A record of a closed view drops its memfd; a record of an unissued
            // view and a third frame of a view fail without retaining theirs.
            let (host, helper) = pair().unwrap();
            let mut channel = FrameChannel::new(host);
            let mut open =
                FrameReceiver::with_identity(0, CefInstanceId::fresh().unwrap(), second_view(), 1);
            let baseline = count();
            let file = test_file(4, SEALS);
            assert!(send(&helper, &notice().encode(false), Some(&file)).unwrap());
            channel.drain([&mut open], second_view()).unwrap();
            assert!(open.inbox.is_empty());
            drop(file);
            assert_eq!(count(), baseline, "closed-view memfd leaked");
            let file = test_file(4, SEALS);
            let unissued = Notice {
                view: second_view().next().unwrap(),
                ..notice()
            };
            assert!(send(&helper, &unissued.encode(false), Some(&file)).unwrap());
            assert!(channel.drain([&mut open], second_view()).is_err());
            drop(file);
            assert_eq!(count(), baseline, "unissued-view memfd leaked");
            let file = test_file(4, SEALS);
            for serial in 1..=3 {
                let frame = Notice {
                    view: second_view(),
                    serial,
                    sequence: serial,
                    ..notice()
                };
                assert!(send(&helper, &frame.encode(false), Some(&file)).unwrap());
            }
            drop(file);
            assert!(matches!(
                channel.drain([&mut open], second_view()),
                Err(WebError::Limit("frame credit exceeded"))
            ));
            drop(open); // The two accepted frames close with their inbox.
            assert_eq!(count(), baseline, "credit violation leaked");
        }
        assert_eq!(count(), initial, "multiplexed channel leaked descriptors");
    }

    fn header(width: u32, height: u32, sequence: u64, generation: u64) -> Header {
        Header {
            kind: crate::cef_ipc::Kind::Frame,
            generation,
            sequence,
            nanos: sequence,
            width,
            height,
            payload: frame_bytes(width, height).unwrap() as u32,
        }
    }
    fn publish(sender: &mut OneViewSender, h: Header, value: u8) {
        sender.begin(h, vec![value; h.payload as usize]).unwrap();
        for _ in 0..256 {
            sender.tick().unwrap();
            if sender
                .slots
                .iter()
                .any(|slot| matches!(slot,Slot::InFlight{notice,..} if notice.sequence==h.sequence))
            {
                return;
            }
        }
        panic!("bounded publication made no progress");
    }
    fn complete(receiver: &mut OneViewReceiver, generation: u64, extent: [u32; 2]) -> OwnedPaint {
        for _ in 0..256 {
            if let Some(frame) = receiver.poll(generation, extent).unwrap() {
                return frame;
            }
        }
        panic!("bounded frame copy made no progress");
    }
    #[test]
    fn two_credits_include_inflight_and_ack_reuse_cannot_free_new_publication() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 7);
        let mut receiver = OneViewReceiver::new(host, 7);
        publish(&mut sender, header(128, 64, 1, 1), 17);
        publish(&mut sender, header(128, 64, 2, 1), 29);
        assert!(!sender.has_credit());
        assert!(sender.begin(header(128, 64, 3, 1), vec![0; 32768]).is_err());
        let old = match sender.slots[0] {
            Slot::InFlight { notice, .. } => notice,
            _ => panic!("first publication"),
        };
        let paint = complete(&mut receiver, 1, [128, 64]);
        assert!(paint.pixels.iter().all(|byte| *byte == 17));
        receiver.recycle(paint).unwrap();
        sender.tick().unwrap();
        assert!(sender.has_credit());
        publish(&mut sender, header(128, 64, 3, 1), 31);
        send(&receiver.channel.socket, &old.encode(true), None).unwrap();
        sender.tick().unwrap();
        assert!(
            !sender.has_credit(),
            "duplicate old ACK must not release reused credit"
        );
        let paint = complete(&mut receiver, 1, [128, 64]);
        assert!(paint.pixels.iter().all(|byte| *byte == 29));
        receiver.recycle(paint).unwrap();
        let paint = complete(&mut receiver, 1, [128, 64]);
        assert!(paint.pixels.iter().all(|byte| *byte == 31));
        receiver.recycle(paint).unwrap();
        sender.tick().unwrap();
        assert!(sender.has_credit());
    }
    #[test]
    fn future_generation_cpu_frame_is_a_protocol_error_without_ack() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper.try_clone().unwrap(), 0);
        let mut receiver = OneViewReceiver::new(host, 0);
        publish(&mut sender, header(1, 1, 1, 2), 79);

        let result = receiver.poll(1, [1, 1]);
        assert!(
            receive(&helper, false).unwrap().is_none(),
            "a future-generation CPU frame must not release its sender credit as stale"
        );
        assert!(
            matches!(result, Err(WebError::Limit(_))),
            "a future-generation CPU frame must report a protocol error: {result:?}"
        );
    }

    #[test]
    fn chunked_copy_resize_discards_and_acks_old_frame_before_current_frame() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 0);
        let mut receiver = OneViewReceiver::new(host, 0);
        publish(&mut sender, header(2048, 1024, 1, 1), 43);
        assert!(receiver.needs_service());
        assert!(receiver.poll(1, [2048, 1024]).unwrap().is_none());
        assert!(receiver.copying.as_ref().unwrap().offset <= WORK_BYTES);
        assert!(receiver.poll(2, [128, 64]).unwrap().is_none());
        assert!(receiver.copying.is_none());
        sender.tick().unwrap();
        assert!(sender.has_credit());
        publish(&mut sender, header(128, 64, 2, 2), 79);
        let frame = complete(&mut receiver, 2, [128, 64]);
        assert_eq!(frame.generation, 2);
        assert!(frame.pixels.iter().all(|byte| *byte == 79));
    }
    #[test]
    fn navigation_cancels_only_unpublished_pixels_and_retains_inflight_credit() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 0);
        let mut receiver = OneViewReceiver::new(host, 0);
        publish(&mut sender, header(128, 64, 1, 1), 31);
        sender
            .begin(header(128, 64, 2, 1), vec![43; 128 * 64 * 4])
            .unwrap();
        assert!(!sender.has_credit());
        sender.discard_unpublished();
        assert!(
            sender.has_credit(),
            "unsent preparation returns exactly its own credit"
        );
        assert_eq!(
            sender
                .slots
                .iter()
                .filter(|slot| matches!(slot, Slot::InFlight { .. }))
                .count(),
            1
        );
        assert_eq!(sender.published_sequence(), Some(1));
        let mut returned = 0;
        while sender.take_recycled().is_some() {
            returned += 1;
        }
        assert_eq!(
            returned, 2,
            "sent CPU snapshot and cancelled preparation return once"
        );
        let old = complete(&mut receiver, 1, [128, 64]);
        receiver.recycle(old).unwrap();
        sender.tick().unwrap();
        publish(&mut sender, header(128, 64, 3, 1), 79);
        let next = complete(&mut receiver, 1, [128, 64]);
        assert!(next.pixels.iter().all(|byte| *byte == 79));
        receiver.recycle(next).unwrap();
        sender.tick().unwrap();
        assert!(sender.slots.iter().all(|slot| matches!(slot, Slot::Free)));
    }
    #[test]
    fn unsealed_wrong_size_and_extra_descriptors_are_rejected() {
        for mode in 0..3 {
            let (host, helper) = pair().unwrap();
            let mut receiver = OneViewReceiver::new(host, 0);
            let file: File = fs::memfd_create(
                c"negative-frame",
                fs::MemfdFlags::CLOEXEC | fs::MemfdFlags::ALLOW_SEALING,
            )
            .unwrap()
            .into();
            fs::ftruncate(&file, if mode == 1 { 8 } else { 4 }).unwrap();
            if mode != 0 {
                fs::fcntl_add_seals(&file, SEALS).unwrap();
            }
            let n = Notice {
                view: CefViewId::FIRST,
                epoch: 0,
                serial: 1,
                generation: 1,
                sequence: 1,
                nanos: 0,
                width: 1,
                height: 1,
                slot: 0,
                bytes: 4,
                base_sequence: 0,
                rect: Rect::full(1, 1),
                full: true,
                document: 1,
                properties: 0,
                ready_barrier: false,
                activation: 0,
                gpu: None,
            };
            if mode == 2 {
                let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
                let mut control = net::SendAncillaryBuffer::new(&mut space);
                let fds = [file.as_fd(), file.as_fd()];
                assert!(control.push(net::SendAncillaryMessage::ScmRights(&fds)));
                net::sendmsg(
                    &helper,
                    &[IoSlice::new(&n.encode(false))],
                    &mut control,
                    net::SendFlags::NOSIGNAL,
                )
                .unwrap();
            } else {
                send(&helper, &n.encode(false), Some(&file)).unwrap();
            }
            assert!(receiver.poll(1, [1, 1]).is_err(), "mode {mode}");
        }
    }
    #[test]
    fn malformed_extent_epoch_and_disconnected_peer_fail_closed() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 9);
        let mut receiver = OneViewReceiver::new(host, 10);
        publish(&mut sender, header(1, 1, 1, 1), 0);
        assert!(receiver.poll(1, [1, 1]).is_err());
        let (host, helper) = pair().unwrap();
        drop(helper);
        assert!(OneViewReceiver::new(host, 0).poll(1, [1, 1]).is_err());
        let n = Notice {
            view: CefViewId::FIRST,
            epoch: 0,
            serial: 1,
            generation: 1,
            sequence: 1,
            nanos: 0,
            width: 8192,
            height: 8192,
            slot: 0,
            bytes: 0,
            base_sequence: 0,
            rect: Rect::full(8192, 8192),
            full: true,
            document: 1,
            properties: 0,
            ready_barrier: false,
            activation: 0,
            gpu: None,
        };
        assert!(Notice::decode(n.encode(false), false).is_err());
    }
    fn pixel_reference(width: u32, height: u32, seed: u8) -> Vec<u8> {
        (0..width * height)
            .flat_map(|i| {
                [
                    seed.wrapping_add(i as u8),
                    (i * 31) as u8,
                    255 - seed,
                    [0, 1, 127, 254, 255][i as usize % 5],
                ]
            })
            .collect()
    }
    fn change(reference: &mut [u8], width: u32, rect: Rect, seed: u8) {
        for y in rect.y..rect.y + rect.height {
            for x in rect.x..rect.x + rect.width {
                let at = ((y * width + x) * 4) as usize;
                reference[at..at + 4].copy_from_slice(&[
                    seed,
                    255 - seed,
                    (x + y) as u8,
                    [0, 1, 127, 254, 255][(x + y) as usize % 5],
                ]);
            }
        }
    }
    fn drain_publications(sender: &mut OneViewSender) {
        for _ in 0..256 {
            sender.tick().unwrap();
            if sender
                .slots
                .iter()
                .all(|s| !matches!(s, Slot::Preparing { .. } | Slot::Ready { .. }))
            {
                return;
            }
        }
        panic!("bounded immutable publication");
    }
    #[test]
    fn damage_fifo_again_coalescing_matches_every_full_reference_channel_without_clone_on_host() {
        let (host, helper) = pair().unwrap();
        net::sockopt::set_socket_send_buffer_size(&helper, 4096).unwrap();
        let mut sender = OneViewSender::new(helper, 17);
        let mut receiver = OneViewReceiver::new(host, 17);
        let mut reference = pixel_reference(7, 5, 13);
        sender
            .begin_damage(
                header(7, 5, 1, 1),
                reference.clone(),
                Damage::Rect(Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                }),
            )
            .unwrap();
        drain_publications(&mut sender);
        let initial = complete(&mut receiver, 1, [7, 5]);
        assert_eq!(&*initial.pixels, reference);
        let canvas_pointer = initial.pixels.as_ptr();
        receiver.recycle(initial).unwrap();
        sender.tick().unwrap();
        // Fill only transport capacity. No receiver polls while fake packets are present.
        let filler = [0; NOTICE_BYTES];
        let queued = (0..4096)
            .take_while(|_| send(&sender.channel.socket, &filler, None).unwrap())
            .count();
        assert!(queued > 0 && queued < 4096);
        let b = Rect {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        change(&mut reference, 7, b, 77);
        let expected_b = reference.clone();
        sender
            .begin_damage(header(7, 5, 2, 1), reference.clone(), Damage::Rect(b))
            .unwrap();
        sender.tick().unwrap();
        assert_eq!(
            sender.published.unwrap().sequence,
            1,
            "AGAIN cannot commit a published base"
        );
        let c = Rect {
            x: 5,
            y: 3,
            width: 2,
            height: 2,
        };
        let d = Rect {
            x: 4,
            y: 2,
            width: 2,
            height: 2,
        };
        change(&mut reference, 7, c, 99);
        change(&mut reference, 7, d, 101);
        let mut coalesced = Damage::Rect(c);
        coalesced.add(Damage::Rect(d));
        sender
            .begin_damage(header(7, 5, 4, 1), reference.clone(), coalesced)
            .unwrap();
        assert!(!sender.has_credit());
        for _ in 0..queued {
            assert_eq!(
                receive(&receiver.channel.socket, false).unwrap().unwrap().0,
                filler
            );
        }
        drain_publications(&mut sender);
        let mut sent = sender
            .slots
            .iter()
            .filter_map(|slot| match slot {
                Slot::InFlight { notice, .. } => Some(*notice),
                _ => None,
            })
            .collect::<Vec<_>>();
        sent.sort_by_key(|notice| notice.serial);
        assert_eq!(
            (sent[0].sequence, sent[0].base_sequence, sent[0].bytes),
            (2, 1, 4)
        );
        assert_eq!((sent[1].sequence, sent[1].base_sequence), (4, 2));
        assert!(
            (sent[1].bytes as usize) < reference.len(),
            "actual packed delta, not full fallback"
        );
        let mut paint = complete(&mut receiver, 1, [7, 5]);
        assert_eq!(&*paint.pixels, expected_b, "every BGRA and alpha byte");
        assert_eq!(
            paint.pixels.as_ptr(),
            canvas_pointer,
            "reuse the same full host canvas"
        );
        assert!(
            receiver.update_waiting(),
            "queued successor permits latest-frame replacement"
        );
        assert!(receiver.poll(1, [7, 5]).unwrap().is_none());
        // Public metadata is not the authoritative lease identity.
        paint.sequence = 999;
        paint.generation = 999;
        paint.width = 1;
        receiver.recycle(paint).unwrap();
        let paint = complete(&mut receiver, 1, [7, 5]);
        assert_eq!(
            &*paint.pixels, reference,
            "skipped snapshots retain all accumulated damage"
        );
        assert_eq!(paint.pixels.as_ptr(), canvas_pointer);
        assert!(!receiver.update_waiting());
        assert!(
            !receiver.needs_service(),
            "final quiet held canvas does not spin"
        );
        for _ in 0..3 {
            assert!(receiver.poll(1, [7, 5]).unwrap().is_none());
            assert_eq!(&*paint.pixels, reference);
        }
        receiver.recycle(paint).unwrap();
        sender.tick().unwrap();
        assert!(sender.has_credit());
    }
    #[test]
    fn orphan_delta_is_rejected_before_any_accepted_canvas_mutation() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 2);
        let mut receiver = OneViewReceiver::new(host, 2);
        let reference = pixel_reference(7, 5, 43);
        sender.begin(header(7, 5, 1, 1), reference.clone()).unwrap();
        drain_publications(&mut sender);
        let paint = complete(&mut receiver, 1, [7, 5]);
        receiver.recycle(paint).unwrap();
        sender.tick().unwrap();
        let file = test_file(4, SEALS);
        let bad = Notice {
            view: CefViewId::FIRST,
            epoch: 2,
            serial: 2,
            generation: 1,
            sequence: 4,
            nanos: 0,
            width: 7,
            height: 5,
            slot: 0,
            bytes: 4,
            base_sequence: 3,
            rect: Rect {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            full: false,
            document: 1,
            properties: 0,
            ready_barrier: false,
            activation: 0,
            gpu: None,
        };
        assert!(send(&sender.channel.socket, &bad.encode(false), Some(&file)).unwrap());
        assert!(matches!(
            receiver.poll(1, [7, 5]),
            Err(WebError::Limit("orphan immutable damage base"))
        ));
        assert_eq!(receiver.canvas.as_ref().unwrap(), &reference);
        assert_eq!(receiver.base.unwrap().sequence, 1);
        let mut invalid = bad.encode(false);
        invalid[72..76].copy_from_slice(&7u32.to_le_bytes());
        assert!(Notice::decode(invalid, false).is_err());
        invalid = bad.encode(false);
        invalid[60..64].copy_from_slice(&5u32.to_le_bytes());
        assert!(Notice::decode(invalid, false).is_err());
        invalid = bad.encode(false);
        invalid[88..92].copy_from_slice(&2u32.to_le_bytes());
        assert!(Notice::decode(invalid, false).is_err());
        invalid = bad.encode(false);
        invalid[92] = 1;
        assert!(Notice::decode(invalid, false).is_err());
    }
    #[test]
    fn abandoned_foreign_and_unleased_canvas_returns_cannot_leave_quiet_pending() {
        for foreign in [false, true] {
            let (host, helper) = pair().unwrap();
            let mut sender = OneViewSender::new(helper, 1);
            let mut receiver = OneViewReceiver::new(host, 1);
            publish(&mut sender, header(1, 1, 1, 1), 9);
            let paint = complete(&mut receiver, 1, [1, 1]);
            if foreign {
                let (other, _peer) = pair().unwrap();
                let mut wrong = OneViewReceiver::new(other, 2);
                assert!(wrong.recycle(paint).is_err());
            } else {
                drop(paint);
            }
            assert!(receiver.needs_service());
            assert!(matches!(
                receiver.poll(1, [1, 1]),
                Err(WebError::Limit(
                    "paint canvas lease abandoned without recycle"
                ))
            ));
        }
        let (host, _peer) = pair().unwrap();
        let mut receiver = OneViewReceiver::new(host, 1);
        let fake = OwnedPaint {
            width: 1,
            height: 1,
            stride: 4,
            pixels: vec![0; 4].into(),
            timestamp: Duration::ZERO,
            sequence: 1,
            generation: 1,
        };
        assert!(receiver.recycle(fake).is_err());
        assert!(receiver.canvas.is_none());
    }
    #[test]
    fn every_extent_or_viewport_generation_transition_requires_full_then_reuses_bounded_canvas() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 4);
        let mut receiver = OneViewReceiver::new(host, 4);
        for (index, (width, height, generation)) in [(7, 5, 1), (11, 9, 2), (3, 2, 3), (3, 2, 4)]
            .into_iter()
            .enumerate()
        {
            let sequence = index as u64 + 1;
            let expected = pixel_reference(width, height, sequence as u8);
            sender
                .begin_damage(
                    header(width, height, sequence, generation),
                    expected.clone(),
                    Damage::Rect(Rect {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                    }),
                )
                .unwrap();
            drain_publications(&mut sender);
            assert!(sender.slots.iter().any(|slot| matches!(slot,Slot::InFlight{notice,..} if notice.sequence==sequence && notice.full && notice.base_sequence==0)));
            let paint = complete(&mut receiver, generation, [width, height]);
            assert_eq!(&*paint.pixels, expected);
            receiver.recycle(paint).unwrap();
            assert!(
                receiver.canvas.as_ref().unwrap().capacity() <= crate::cef_ipc::MAX_FRAME_BYTES
            );
            sender.tick().unwrap();
        }
    }
    #[test]
    fn same_extent_full_frames_reuse_the_recycled_canvas() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 4);
        let mut receiver = OneViewReceiver::new(host, 4);
        let first = pixel_reference(7, 5, 13);
        sender.begin(header(7, 5, 1, 1), first.clone()).unwrap();
        drain_publications(&mut sender);
        let paint = complete(&mut receiver, 1, [7, 5]);
        assert_eq!(&*paint.pixels, first, "first full frame");
        receiver.recycle(paint).unwrap();
        let canvas_pointer = receiver.canvas.as_ref().unwrap().as_ptr();
        sender.tick().unwrap();

        let second = pixel_reference(7, 5, 79);
        sender.begin(header(7, 5, 2, 1), second.clone()).unwrap();
        drain_publications(&mut sender);
        let paint = complete(&mut receiver, 1, [7, 5]);
        assert_eq!(&*paint.pixels, second, "second full frame");
        assert_eq!(paint.pixels.as_ptr(), canvas_pointer, "recycled canvas");
        receiver.recycle(paint).unwrap();
    }

    #[test]
    fn full_frames_match_the_canvas_length_after_growth_and_shrink() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 4);
        let mut receiver = OneViewReceiver::new(host, 4);
        for (width, height, generation) in [(7, 5, 1), (11, 9, 2), (3, 2, 3)] {
            let expected = pixel_reference(width, height, generation as u8);
            sender
                .begin(
                    header(width, height, generation, generation),
                    expected.clone(),
                )
                .unwrap();
            drain_publications(&mut sender);
            let paint = complete(&mut receiver, generation, [width, height]);
            assert_eq!(paint.pixels.len(), (width * height * 4) as usize);
            assert_eq!(&*paint.pixels, expected, "full frame at {width}x{height}");
            receiver.recycle(paint).unwrap();
            sender.tick().unwrap();
        }
    }

    #[test]
    fn large_full_frame_is_published_only_after_the_copy_finishes() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 4);
        let mut receiver = OneViewReceiver::new(host, 4);
        let extent = [1024, 1024];
        let [width, height] = extent;
        let expected = pixel_reference(width, height, 13);
        assert!(
            expected.len() > WORK_BYTES,
            "frame must span multiple polls"
        );
        sender
            .begin(header(width, height, 1, 1), expected.clone())
            .unwrap();
        drain_publications(&mut sender);

        assert!(
            receiver.poll(1, extent).unwrap().is_none(),
            "first poll cannot publish a frame larger than its byte budget"
        );
        let copy = receiver.copying.as_ref().expect("partial full frame copy");
        assert!(copy.offset <= WORK_BYTES && copy.offset < expected.len());
        let paint = complete(&mut receiver, 1, extent);
        assert!(paint.pixels.as_ref() == expected.as_slice(), "full frame");
        receiver.recycle(paint).unwrap();
    }

    #[test]
    fn generation_change_overwrites_the_canvas_from_an_interrupted_full_copy() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 4);
        let mut receiver = OneViewReceiver::new(host, 4);
        let extent = [1024, 1024];
        let [width, height] = extent;
        let first = pixel_reference(width, height, 13);
        assert!(first.len() > WORK_BYTES, "frame must span multiple polls");
        sender
            .begin(header(width, height, 1, 1), first.clone())
            .unwrap();
        drain_publications(&mut sender);
        let paint = complete(&mut receiver, 1, extent);
        assert!(
            paint.pixels.as_ref() == first.as_slice(),
            "first full frame"
        );
        receiver.recycle(paint).unwrap();
        sender.tick().unwrap();

        let interrupted = pixel_reference(width, height, 79);
        sender
            .begin(header(width, height, 2, 1), interrupted.clone())
            .unwrap();
        drain_publications(&mut sender);
        let copied = (0..256)
            .find_map(|_| {
                assert!(
                    receiver.poll(1, extent).unwrap().is_none(),
                    "incomplete frame must not be published"
                );
                let copy = receiver.copying.as_ref().expect("partial full frame copy");
                (copy.offset > 0).then_some(copy.offset)
            })
            .expect("bounded copy made partial progress");
        assert!(copied < interrupted.len(), "copy must still be in progress");

        assert!(
            receiver.poll(2, extent).unwrap().is_none(),
            "generation change must discard the incomplete frame"
        );
        assert!(receiver.copying.is_none());
        assert!(receiver.base.is_none());
        let canvas = receiver.canvas.as_ref().unwrap();
        assert_eq!(
            canvas.len(),
            first.len(),
            "discarded copy retains the canvas"
        );
        assert!(
            canvas[..copied] == interrupted[..copied],
            "overwritten prefix"
        );
        assert!(canvas[copied..] == first[copied..], "untouched suffix");
        sender.tick().unwrap();

        let expected = pixel_reference(width, height, 157);
        sender
            .begin(header(width, height, 3, 2), expected.clone())
            .unwrap();
        drain_publications(&mut sender);
        let paint = complete(&mut receiver, 2, extent);
        assert_eq!(paint.generation, 2);
        assert!(
            paint.pixels.as_ref() == expected.as_slice(),
            "new generation must overwrite the entire canvas"
        );
        receiver.recycle(paint).unwrap();
    }

    fn publish_document(
        sender: &mut OneViewSender,
        sequence: u64,
        generation: u64,
        document: u64,
        ready: bool,
        color: u8,
    ) {
        sender
            .begin_view_damage(
                header(2, 2, sequence, generation),
                Pixels::Cpu(vec![color; 16]),
                Damage::Full,
                document,
                0,
                ready,
            )
            .unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        while sender
            .slots
            .iter()
            .any(|slot| matches!(slot, Slot::Preparing { .. } | Slot::Ready { .. }))
        {
            assert!(Instant::now() < until, "bounded document publication");
            sender.tick().unwrap();
        }
    }
    #[test]
    fn exact_catchup_copy_opens_ready_for_the_same_static_frame_and_old_lease_keeps_identity() {
        let (host, helper) = pair().unwrap();
        let instance = CefInstanceId::fresh().unwrap();
        let mut receiver = OneViewReceiver::with_identity(host, 0, instance, CefViewId::FIRST, 1);
        let mut sender = OneViewSender::new(helper, 0);
        publish_document(&mut sender, 1, 1, 1, false, 31);
        let mut p = complete(&mut receiver, 1, [2, 2]);
        let identity = p.source_identity().unwrap();
        assert_eq!(
            receiver.document_state(),
            CefDocumentState::Pending(identity)
        );
        p.generation = 999;
        p.sequence = 999;
        p.width = 999;
        assert_eq!(
            p.source_identity(),
            Some(identity),
            "public mutable headers cannot retag provenance"
        );
        receiver.recycle(p).unwrap();
        sender.tick().unwrap();
        publish_document(&mut sender, 2, 1, 1, true, 79);
        let q = complete(&mut receiver, 1, [2, 2]);
        assert_eq!(
            receiver.document_state(),
            CefDocumentState::Ready {
                identity,
                through_sequence: 2
            }
        );
        assert_eq!(q.source_identity(), Some(identity));
        assert!(q.pixels.iter().all(|byte| *byte == 79));
        assert!(
            !receiver.needs_service(),
            "healthy final static lease has no idle work"
        );
        sender.document_pending(1, 2, 0).unwrap();
        sender.tick().unwrap();
        assert!(
            receiver.poll(1, [2, 2]).unwrap().is_none(),
            "held lease cannot be silently replaced"
        );
        assert_eq!(
            q.source_identity(),
            Some(identity),
            "old in-flight pixels never relabel"
        );
        assert!(
            receiver.update_waiting(),
            "queued control requests lease return"
        );
        assert_eq!(
            receiver.document_state(),
            CefDocumentState::Ready {
                identity,
                through_sequence: 2
            },
            "held lease keeps observed old state until caller returns it"
        );
        assert!(
            q.pixels.iter().all(|byte| *byte == 79),
            "queued navigation never mutates old canvas"
        );
        receiver.recycle(q).unwrap();
        assert!(receiver.poll(1, [2, 2]).unwrap().is_none());
        let next = CefFrameIdentity::new(instance, CefViewId::FIRST, 0, 1, 2, 0);
        assert_eq!(receiver.document_state(), CefDocumentState::Pending(next));
        publish_document(&mut sender, 3, 1, 2, true, 157);
        let next_frame = complete(&mut receiver, 1, [2, 2]);
        assert_eq!(next_frame.source_identity(), Some(next));
        assert_eq!(
            receiver.document_state(),
            CefDocumentState::Ready {
                identity: next,
                through_sequence: 3
            }
        );
        receiver.recycle(next_frame).unwrap();
        sender.tick().unwrap();
    }
    #[test]
    fn discarded_old_viewport_catchup_never_opens_ready_for_new_viewport() {
        let (host, helper) = pair().unwrap();
        let instance = CefInstanceId::fresh().unwrap();
        let mut receiver = OneViewReceiver::with_identity(host, 0, instance, CefViewId::FIRST, 1);
        let mut sender = OneViewSender::new(helper, 0);
        publish_document(&mut sender, 1, 1, 1, true, 31);
        assert!(receiver.poll(2, [2, 2]).unwrap().is_none());
        sender.tick().unwrap();
        assert!(matches!(
            receiver.document_state(),
            CefDocumentState::Pending(_)
        ));
        publish_document(&mut sender, 2, 2, 1, false, 79);
        let seed = complete(&mut receiver, 2, [2, 2]);
        assert!(matches!(
            receiver.document_state(),
            CefDocumentState::Pending(_)
        ));
        receiver.recycle(seed).unwrap();
        sender.tick().unwrap();
        publish_document(&mut sender, 3, 2, 1, true, 157);
        let q = complete(&mut receiver, 2, [2, 2]);
        assert_eq!(
            receiver.document_state(),
            CefDocumentState::Ready {
                identity: q.source_identity().unwrap(),
                through_sequence: 3
            }
        );
        receiver.recycle(q).unwrap();
        sender.tick().unwrap();
    }
    #[test]
    fn document_control_requires_no_fd_and_unknown_or_nonfull_ready_flags_fail_closed() {
        let pending = DocumentPending {
            view: CefViewId::FIRST,
            epoch: 0,
            generation: 1,
            document: 1,
            properties: 0,
        };
        let (host, helper) = pair().unwrap();
        let file = test_file(4, SEALS);
        assert!(send(&helper, &pending.encode(), Some(&file)).unwrap());
        assert!(
            receive(&host, true).is_err(),
            "Pending with FD must close/reject its descriptor"
        );
        let mut n = notice();
        n.ready_barrier = true;
        n.full = false;
        n.base_sequence = 1;
        n.sequence = 2;
        assert!(Notice::decode(n.encode(false), false).is_err());
        let mut bytes = notice().encode(false);
        bytes[92..96].copy_from_slice(&8u32.to_le_bytes());
        assert!(Notice::decode(bytes, false).is_err());
        let mut bytes = pending.encode();
        bytes[40] = 1;
        assert!(DocumentPending::decode(bytes).is_err());
        let (host, helper) = pair().unwrap();
        let instance = CefInstanceId::fresh().unwrap();
        let mut receiver = OneViewReceiver::with_identity(host, 0, instance, CefViewId::FIRST, 1);
        assert!(send(&helper, &notice().encode(false), Some(&file)).unwrap());
        assert!(
            matches!(
                receiver.poll(1, [1, 1]),
                Err(WebError::Limit(
                    "paint does not match observed CEF document"
                ))
            ),
            "missing Pending cannot be inferred from pixels"
        );
        assert!(receiver.canvas.is_none());
    }
    #[test]
    fn blocked_pending_status_coalesces_one_unsent_record_without_spending_credit() {
        let (host, helper) = pair().unwrap();
        net::sockopt::set_socket_send_buffer_size(&helper, 4096).unwrap();
        let filler = [0; NOTICE_BYTES];
        let queued = (0..4096)
            .find(|_| !send(&helper, &filler, None).unwrap())
            .unwrap();
        let mut sender = OneViewSender::new(helper, 0);
        sender.document_pending(1, 1, 0).unwrap();
        sender.tick().unwrap();
        assert_eq!(sender.pending_status.unwrap().document, 1);
        sender.document_pending(1, 2, 0).unwrap();
        sender.tick().unwrap();
        assert_eq!(sender.pending_status.unwrap().document, 2);
        assert!(sender.slots.iter().all(|slot| matches!(slot, Slot::Free)));
        assert!(sender.document_pending(1, 1, 0).is_err());
        for _ in 0..queued {
            assert_eq!(receive(&host, false).unwrap().unwrap().0, filler);
        }
        sender.tick().unwrap();
        let (bytes, fd) = receive(&host, true).unwrap().unwrap();
        assert!(fd.is_none());
        assert_eq!(DocumentPending::decode(bytes).unwrap().document, 2);
        assert!(sender.pending_status.is_none());
        assert!(receive(&host, true).unwrap().is_none());
    }
    #[test]
    fn late_old_document_notice_after_pending_is_rejected_before_canvas_mutation() {
        let (host, helper) = pair().unwrap();
        let instance = CefInstanceId::fresh().unwrap();
        let mut receiver = OneViewReceiver::with_identity(host, 0, instance, CefViewId::FIRST, 1);
        let mut sender = OneViewSender::new(helper, 0);
        publish_document(&mut sender, 1, 1, 1, true, 31);
        let old = complete(&mut receiver, 1, [2, 2]);
        receiver.recycle(old).unwrap();
        sender.tick().unwrap();
        sender.document_pending(1, 2, 0).unwrap();
        sender.tick().unwrap();
        assert!(receiver.poll(1, [2, 2]).unwrap().is_none());
        let stale = Notice {
            serial: 2,
            sequence: 2,
            width: 2,
            height: 2,
            bytes: 16,
            rect: Rect::full(2, 2),
            ready_barrier: true,
            ..notice()
        };
        let file = test_file(16, SEALS);
        assert!(send(&sender.channel.socket, &stale.encode(false), Some(&file)).unwrap());
        assert!(matches!(
            receiver.poll(1, [2, 2]),
            Err(WebError::Limit(
                "paint does not match observed CEF document"
            ))
        ));
        assert_eq!(receiver.canvas.as_deref(), Some([31; 16].as_slice()));
        assert_eq!(
            receiver.document_state(),
            CefDocumentState::Pending(CefFrameIdentity::new(
                instance,
                CefViewId::FIRST,
                0,
                1,
                2,
                0
            ))
        );
    }
    fn publish_ready_header(sender: &mut OneViewSender, h: Header, color: u8) {
        sender
            .begin_view_damage(
                h,
                Pixels::Cpu(vec![color; h.payload as usize]),
                Damage::Full,
                1,
                0,
                true,
            )
            .unwrap();
        for _ in 0..256 {
            sender.tick().unwrap();
            if sender.slots.iter().any(
                |slot| matches!(slot, Slot::InFlight {notice,..} if notice.sequence == h.sequence),
            ) {
                return;
            }
        }
        panic!("bounded ready publication did not send");
    }
    fn await_large_partial_q(receiver: &mut OneViewReceiver) {
        for _ in 0..256 {
            assert!(receiver.poll(1, [2048, 1024]).unwrap().is_none());
            let copy = receiver
                .copying
                .as_ref()
                .expect("large Q has a bounded copy cursor");
            assert!(copy.notice.ready_barrier && copy.notice.full);
            assert!(matches!(
                receiver.document_state(),
                CefDocumentState::Pending(_)
            ));
            if copy.offset > 0 {
                return;
            }
        }
        panic!("bounded copy did not make partial progress");
    }
    #[test]
    fn large_catchup_barrier_stays_pending_until_its_exact_full_copy_finishes() {
        let (host, helper) = pair().unwrap();
        let instance = CefInstanceId::fresh().unwrap();
        let mut receiver = OneViewReceiver::with_identity(host, 0, instance, CefViewId::FIRST, 1);
        let mut sender = OneViewSender::new(helper, 0);
        publish_ready_header(&mut sender, header(2048, 1024, 1, 1), 79);
        await_large_partial_q(&mut receiver);
        let copy = receiver
            .copying
            .as_ref()
            .expect("Q exceeds one bounded copy slice");
        assert!(copy.notice.ready_barrier && copy.notice.full);
        assert!(
            copy.offset > 0
                && copy.offset <= WORK_BYTES
                && copy.offset < copy.notice.bytes as usize
        );
        let identity = CefFrameIdentity::new(instance, CefViewId::FIRST, 0, 1, 1, 0);
        assert_eq!(
            receiver.document_state(),
            CefDocumentState::Pending(identity)
        );
        let q = (0..256)
            .find_map(|_| {
                let frame = receiver.poll(1, [2048, 1024]).unwrap();
                if frame.is_none() {
                    assert_eq!(
                        receiver.document_state(),
                        CefDocumentState::Pending(identity),
                        "partial Q must not promote"
                    );
                }
                frame
            })
            .expect("bounded remaining Q copy");
        assert_eq!(q.source_identity(), Some(identity));
        assert_eq!(q.pixels.len(), 2048 * 1024 * 4);
        assert!(q.pixels.iter().all(|byte| *byte == 79));
        assert_eq!(
            receiver.document_state(),
            CefDocumentState::Ready {
                identity,
                through_sequence: q.sequence
            }
        );
        receiver.recycle(q).unwrap();
        sender.tick().unwrap();
    }
    #[test]
    fn resize_cancels_partial_ready_catchup_without_promoting_its_old_viewport() {
        let (host, helper) = pair().unwrap();
        let instance = CefInstanceId::fresh().unwrap();
        let mut receiver = OneViewReceiver::with_identity(host, 0, instance, CefViewId::FIRST, 1);
        let mut sender = OneViewSender::new(helper, 0);
        publish_ready_header(&mut sender, header(2048, 1024, 1, 1), 31);
        await_large_partial_q(&mut receiver);
        assert!(receiver.copying.as_ref().unwrap().notice.ready_barrier);
        assert!(receiver.poll(2, [2, 2]).unwrap().is_none());
        assert!(receiver.copying.is_none());
        assert!(
            matches!(receiver.document_state(), CefDocumentState::Pending(_)),
            "old partial Q is ACK/discard only"
        );
        sender.tick().unwrap();
        assert!(sender.slots.iter().all(|slot| matches!(slot, Slot::Free)));
        publish_document(&mut sender, 2, 2, 1, true, 157);
        let q = complete(&mut receiver, 2, [2, 2]);
        let identity = CefFrameIdentity::new(instance, CefViewId::FIRST, 0, 2, 1, 0);
        assert_eq!(q.source_identity(), Some(identity));
        assert!(q.pixels.iter().all(|byte| *byte == 157));
        assert_eq!(
            receiver.document_state(),
            CefDocumentState::Ready {
                identity,
                through_sequence: 2
            }
        );
        receiver.recycle(q).unwrap();
        sender.tick().unwrap();
    }
    fn finish_activation_publication(sender: &mut OneViewSender) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while sender
            .slots
            .iter()
            .any(|slot| matches!(slot, Slot::Preparing { .. } | Slot::Ready { .. }))
        {
            assert!(Instant::now() < deadline);
            sender.tick().unwrap();
        }
    }
    #[test]
    fn exact_activation_full_is_coherent_static_receipt_and_never_an_ordinary_patch_base() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 0);
        let mut receiver = OneViewReceiver::new(host, 0);
        publish_document(&mut sender, 1, 1, 1, true, 19);
        let initial = complete(&mut receiver, 1, [2, 2]);
        let identity = initial.source_identity().unwrap();
        assert!(initial.activation_receipt().is_none());
        receiver.recycle(initial).unwrap();
        sender.tick().unwrap();
        sender.activation_pending(1, 1, 0, 1).unwrap();
        sender
            .begin_activation(header(2, 2, 2, 1), vec![41; 16], 1, 0, 1)
            .unwrap();
        finish_activation_publication(&mut sender);
        let mut capture = complete(&mut receiver, 1, [2, 2]);
        let receipt = capture.activation_receipt().unwrap();
        assert_eq!(receipt.frame_identity(), identity);
        assert_eq!(receipt.sequence(), 2);
        assert!(capture.pixels.iter().all(|v| *v == 41));
        // Public diagnostics may be mutated; the exact witness must still derive
        // only from the completed copy's immutable private lease, including seq.
        capture.width = 0;
        capture.height = 0;
        capture.stride = usize::MAX;
        capture.sequence = u64::MAX;
        capture.generation = u64::MAX;
        capture.timestamp = Duration::MAX;
        assert_eq!(capture.activation_receipt(), Some(receipt));
        assert_eq!(capture.source_identity(), Some(identity));
        println!(
            "CEF_LAYOUT owned_paint_bytes={} poll_bytes={}",
            std::mem::size_of::<OwnedPaint>(),
            std::mem::size_of::<crate::CefPoll>()
        );
        for _ in 0..3 {
            assert_eq!(
                receiver.activation_state(),
                crate::CefActivationState::Captured(receipt)
            );
        }
        receiver.recycle(capture).unwrap();
        assert!(receiver.base.is_none());
        sender.tick().unwrap();
        // Even a mistaken caller-supplied rect must restart FULL after PNG origin.
        sender
            .begin_view_damage(
                header(2, 2, 3, 1),
                Pixels::Cpu(vec![59; 16]),
                Damage::Rect(Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                }),
                1,
                0,
                false,
            )
            .unwrap();
        assert!(sender.slots.iter().any(
            |slot| matches!(slot,Slot::Preparing{notice,..} if notice.sequence==3 && notice.full)
        ));
        finish_activation_publication(&mut sender);
        let ordinary = complete(&mut receiver, 1, [2, 2]);
        assert!(ordinary.activation_receipt().is_none());
        assert!(ordinary.pixels.iter().all(|v| *v == 59));
        assert_eq!(
            receiver.activation_state(),
            crate::CefActivationState::Captured(receipt)
        );
        assert_ne!(ordinary.sequence, receipt.sequence());
        receiver.recycle(ordinary).unwrap();
    }
    #[test]
    fn no_listener_full_has_stable_fallback_but_no_capture_receipt() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 0);
        let mut receiver = OneViewReceiver::new(host, 0);
        publish_document(&mut sender, 1, 1, 1, true, 0);
        let q = complete(&mut receiver, 1, [2, 2]);
        let identity = q.source_identity().unwrap();
        receiver.recycle(q).unwrap();
        sender.tick().unwrap();
        sender.activation_pending(1, 1, 0, 1).unwrap();
        sender
            .begin_activation(header(2, 2, 2, 1), vec![0; 16], 1, 0, 2)
            .unwrap();
        finish_activation_publication(&mut sender);
        let fallback = complete(&mut receiver, 1, [2, 2]);
        assert!(fallback.activation_receipt().is_none());
        assert_eq!(
            receiver.activation_state(),
            crate::CefActivationState::NoListenerReady {
                identity,
                through_sequence: 2
            }
        );
        receiver.recycle(fallback).unwrap();
        assert!(receiver.poll(1, [2, 2]).unwrap().is_none());
        assert_eq!(
            receiver.activation_state(),
            crate::CefActivationState::NoListenerReady {
                identity,
                through_sequence: 2
            }
        );
    }
    #[test]
    fn partial_activation_copy_cannot_publish_receipt_and_resize_cancels_it() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 0);
        let mut receiver = OneViewReceiver::new(host, 0);
        publish_ready_header(&mut sender, header(2048, 1024, 1, 1), 19);
        let q = complete(&mut receiver, 1, [2048, 1024]);
        receiver.recycle(q).unwrap();
        sender.tick().unwrap();
        sender.activation_pending(1, 1, 0, 1).unwrap();
        sender
            .begin_activation(header(2048, 1024, 2, 1), vec![42; 2048 * 1024 * 4], 1, 0, 1)
            .unwrap();
        finish_activation_publication(&mut sender);
        assert!(receiver.poll(1, [2048, 1024]).unwrap().is_none());
        assert!(
            receiver
                .copying
                .as_ref()
                .is_some_and(|copy| copy.offset < copy.notice.bytes as usize)
        );
        assert!(matches!(
            receiver.activation_state(),
            crate::CefActivationState::Pending(_)
        ));
        assert!(receiver.poll(2, [2, 2]).unwrap().is_none());
        assert!(receiver.copying.is_none());
        assert!(!matches!(
            receiver.activation_state(),
            crate::CefActivationState::Captured(_)
        ));
        sender.tick().unwrap();
        publish_document(&mut sender, 3, 2, 1, true, 17);
        let current = complete(&mut receiver, 2, [2, 2]);
        assert!(current.activation_receipt().is_none());
        assert!(matches!(
            receiver.activation_state(),
            crate::CefActivationState::Pending(_)
        ));
        receiver.recycle(current).unwrap();
    }
    #[test]
    fn activation_flags_and_control_require_exact_full_reserved_envelope() {
        for kind in [1, 2] {
            let mut n = notice();
            n.activation = kind;
            assert_eq!(Notice::decode(n.encode(false), false).unwrap(), n);
        }
        let mut n = notice();
        n.activation = 3;
        assert!(Notice::decode(n.encode(false), false).is_err());
        n.activation = 1;
        n.ready_barrier = true;
        assert!(Notice::decode(n.encode(false), false).is_err());
        n.ready_barrier = false;
        n.full = false;
        n.sequence = 2;
        n.base_sequence = 1;
        assert!(Notice::decode(n.encode(false), false).is_err());
        let pending = ActivationPending {
            document: DocumentPending {
                view: CefViewId::FIRST,
                epoch: 0,
                generation: 1,
                document: 1,
                properties: 0,
            },
            floor: 7,
        };
        assert_eq!(
            ActivationPending::decode(pending.encode()).unwrap(),
            pending
        );
        let mut bad = pending.encode();
        bad[48] = 1;
        assert!(ActivationPending::decode(bad).is_err());
        let (host, helper) = pair().unwrap();
        let file: File =
            fs::memfd_create(c"invalid-activation-control-fd", fs::MemfdFlags::CLOEXEC)
                .unwrap()
                .into();
        assert!(send(&helper, &pending.encode(), Some(&file)).unwrap());
        assert!(receive(&host, true).is_err());
    }

    /// Consumer model of a GPU texture: applies `PaintDamage` regions only on top of
    /// the exact base it holds, otherwise uploads the whole paint.
    #[derive(Default)]
    struct Texture {
        pixels: Vec<u8>,
        extent: [u32; 2],
        base: Option<(CefFrameIdentity, u64)>,
        bytes: u64,
        full: u64,
    }
    impl Texture {
        fn upload(&mut self, paint: &mut OwnedPaint) {
            let identity = paint.source_identity().unwrap();
            let extent = [paint.width, paint.height];
            match paint.damage() {
                PaintDamage::Region {
                    base_sequence,
                    x,
                    y,
                    width,
                    height,
                } if self.base == Some((identity, base_sequence)) && self.extent == extent => {
                    for row in y..y + height {
                        let at = (row * paint.width + x) as usize * 4;
                        let end = at + width as usize * 4;
                        self.pixels[at..end].copy_from_slice(&paint.pixels[at..end]);
                    }
                    self.bytes += u64::from(width * height * 4);
                }
                _ => {
                    self.pixels = paint.pixels.to_vec();
                    self.extent = extent;
                    self.bytes += self.pixels.len() as u64;
                    self.full += 1;
                }
            }
            paint.mark_uploaded();
            self.base = Some((identity, paint.sequence));
        }
    }
    #[test]
    fn partial_uploads_rebuild_every_full_reference_and_count_uploaded_bytes() {
        let (host, helper) = pair().unwrap();
        let mut sender = OneViewSender::new(helper, 9);
        let mut receiver = OneViewReceiver::new(host, 9);
        let [mut width, mut height] = [64u32, 32];
        let mut generation = 1;
        let mut reference = pixel_reference(width, height, 3);
        let mut texture = Texture::default();
        let mut full_bytes = 0u64;
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        // (damage, uploaded?, resize-before): dropped paints keep their damage in the
        // next one; a resize starts a new generation that must be uploaded whole.
        let steps: [(Option<Rect>, bool, bool); 10] = [
            (None, true, false),
            (Some(rect(3, 4, 5, 2)), true, false),
            (Some(rect(60, 30, 4, 2)), false, false),
            (Some(rect(0, 0, 1, 1)), true, false),
            (Some(rect(10, 10, 20, 1)), true, false),
            (Some(rect(10, 11, 20, 1)), true, false),
            (None, true, true),
            (Some(rect(1, 1, 2, 2)), false, false),
            (Some(rect(7, 2, 3, 3)), true, false),
            (Some(rect(0, 23, 40, 1)), true, false),
        ];
        for (index, (damage, upload, resize)) in steps.into_iter().enumerate() {
            let sequence = index as u64 + 1;
            if resize {
                [width, height] = [40, 24];
                generation += 1;
                reference = pixel_reference(width, height, 5);
            }
            let damage = match damage {
                Some(area) => {
                    change(&mut reference, width, area, sequence as u8 * 17);
                    Damage::Rect(area)
                }
                None => Damage::Full,
            };
            sender
                .begin_damage(
                    header(width, height, sequence, generation),
                    reference.clone(),
                    damage,
                )
                .unwrap();
            drain_publications(&mut sender);
            let mut paint = complete(&mut receiver, generation, [width, height]);
            assert_eq!(&*paint.pixels, reference);
            if upload {
                texture.upload(&mut paint);
                full_bytes += reference.len() as u64;
                assert_eq!(texture.pixels, reference, "step {index}: bit-exact texture");
            }
            receiver.recycle(paint).unwrap();
            sender.tick().unwrap();
        }
        // Full uploads: first paint and the resize. Dropped steps 3 and 8 are folded
        // into the next region (bounding boxes 64x32 and 9x4).
        assert_eq!(texture.full, 2);
        assert_eq!(
            texture.bytes,
            (64 * 32 + 5 * 2 + 64 * 32 + 20 + 20 + 40 * 24 + 9 * 4 + 40) * 4
        );
        assert!(texture.bytes < full_bytes);
        eprintln!(
            "synthetic web upload bytes: partial={} full={} uploads=8",
            texture.bytes, full_bytes
        );
    }

    fn second_view() -> CefViewId {
        CefViewId::FIRST.next().unwrap()
    }
    /// Both ends of one channel carrying views 1 and 2.
    struct TwoViews {
        publish: PublishChannel,
        senders: [FrameSender; 2],
        channel: FrameChannel,
        receivers: [FrameReceiver; 2],
    }
    impl TwoViews {
        fn new(epoch: u64) -> Self {
            let (host, helper) = pair().unwrap();
            let instance = CefInstanceId::fresh().unwrap();
            Self {
                publish: PublishChannel::new(helper),
                senders: [
                    FrameSender::new(CefViewId::FIRST, epoch),
                    FrameSender::new(second_view(), epoch),
                ],
                channel: FrameChannel::new(host),
                receivers: [
                    FrameReceiver::with_identity(epoch, instance, CefViewId::FIRST, 1),
                    FrameReceiver::with_identity(epoch, instance, second_view(), 1),
                ],
            }
        }
        fn tick(&mut self) {
            let [first, second] = &mut self.senders;
            self.publish
                .dispatch_acks(&mut [first, second], second_view())
                .unwrap();
            first.tick(&self.publish).unwrap();
            second.tick(&self.publish).unwrap();
        }
        fn drain(&mut self) -> Result<(), WebError> {
            let [first, second] = &mut self.receivers;
            self.channel.drain([first, second], second_view())
        }
        fn publish(&mut self, view: usize, h: Header, value: u8) {
            self.senders[view]
                .begin(h, vec![value; h.payload as usize])
                .unwrap();
            for _ in 0..256 {
                self.tick();
                if self.senders[view].published_sequence() == Some(h.sequence) {
                    return;
                }
            }
            panic!("bounded publication made no progress");
        }
        fn complete(&mut self, view: usize) -> OwnedPaint {
            for _ in 0..256 {
                self.drain().unwrap();
                if let Some(frame) = self.receivers[view].poll(&self.channel, 1, [2, 2]).unwrap() {
                    return frame;
                }
            }
            panic!("bounded frame copy made no progress");
        }
        fn recycle(&mut self, view: usize, paint: OwnedPaint) {
            self.receivers[view].recycle(&self.channel, paint).unwrap();
        }
    }

    #[test]
    fn two_views_share_the_channel_with_independent_credits() {
        let mut views = TwoViews::new(3);
        views.publish(0, header(2, 2, 1, 1), 11);
        views.publish(0, header(2, 2, 2, 1), 12);
        assert!(!views.senders[0].has_credit());
        assert!(views.senders[1].has_credit(), "view 2 keeps both credits");
        views.publish(1, header(2, 2, 1, 1), 21);
        views.publish(1, header(2, 2, 2, 1), 22);
        assert!(!views.senders[1].has_credit());

        let paint = views.complete(1);
        assert_eq!((paint.sequence, paint.pixels[0]), (1, 21));
        views.recycle(1, paint);
        views.tick();
        assert!(
            views.senders[1].has_credit(),
            "view 2 ACK frees a view 2 credit"
        );
        assert!(!views.senders[0].has_credit(), "and never a view 1 credit");

        for (view, expected) in [(0, [11, 12]), (1, [22, 22])] {
            let paint = views.complete(view);
            assert_eq!(paint.pixels[0], expected[0]);
            assert_eq!(
                paint.source_identity().map(CefFrameIdentity::view),
                Some(views.receivers[view].view)
            );
            views.recycle(view, paint);
            if view == 0 {
                let paint = views.complete(0);
                assert_eq!(paint.pixels[0], expected[1]);
                views.recycle(0, paint);
            }
        }
        views.tick();
        assert!(views.senders.iter().all(FrameSender::has_credit));
    }

    #[test]
    fn unpolled_view_does_not_block_the_other_stream() {
        let mut views = TwoViews::new(0);
        views.publish(0, header(2, 2, 1, 1), 1);
        views.publish(0, header(2, 2, 2, 1), 2);
        for sequence in 1..=8 {
            views.publish(1, header(2, 2, sequence, 1), sequence as u8);
            let paint = views.complete(1);
            assert_eq!(paint.sequence, sequence);
            assert!(paint.pixels.iter().all(|byte| *byte == sequence as u8));
            views.recycle(1, paint);
        }
        // View 1 still holds exactly its two unread frames.
        assert_eq!(views.receivers[0].inbox.frames, 2);
        assert!(views.receivers[0].update_waiting());
        assert!(!views.receivers[1].update_waiting());
        let paint = views.complete(0);
        assert_eq!(paint.sequence, 1);
        views.recycle(0, paint);
    }

    #[test]
    fn unpolled_view_inbox_coalesces_records_after_its_last_frame() {
        let mut views = TwoViews::new(0);
        views.publish(0, header(2, 2, 1, 1), 1);
        let sender = &mut views.senders[0];
        sender.document_pending(1, 2, 0).unwrap();
        views.tick();
        views.drain().unwrap();
        views.senders[0].document_pending(1, 3, 0).unwrap();
        views.tick();
        views.drain().unwrap();
        views.senders[0].activation_pending(1, 3, 0, 4).unwrap();
        views.tick();
        views.drain().unwrap();
        views.senders[0].activation_pending(1, 3, 0, 5).unwrap();
        views.tick();
        views.drain().unwrap();
        let shape: Vec<_> = views.receivers[0]
            .inbox
            .records
            .iter()
            .map(|record| match record {
                Record::Frame(notice, _) => (0, notice.document, 0),
                Record::Document(pending) => (1, pending.document, 0),
                Record::Activation(pending) => (2, pending.document.document, pending.floor),
            })
            .collect();
        assert_eq!(shape, [(1, 1, 0), (0, 1, 0), (1, 3, 0), (2, 3, 5)]);

        // A record moving back from the coalesced one stays a protocol violation.
        let stale = DocumentPending {
            view: CefViewId::FIRST,
            epoch: 0,
            generation: 1,
            document: 2,
            properties: 0,
        };
        raw_packet(&views.publish.socket, &stale.encode(), &[]);
        assert!(matches!(
            views.drain(),
            Err(WebError::Limit("stale CEF document Pending record"))
        ));

        let paint = views.complete(0);
        assert_eq!(paint.sequence, 1);
        views.recycle(0, paint);
        assert!(
            views.receivers[0]
                .poll(&views.channel, 1, [2, 2])
                .unwrap()
                .is_none()
        );
        assert_eq!(
            views.receivers[0]
                .document_state()
                .identity()
                .document_revision()
                .get(),
            3
        );
        assert!(views.receivers[0].inbox.is_empty());
    }

    #[test]
    fn third_frame_of_a_view_is_a_credit_violation() {
        let (host, helper) = pair().unwrap();
        let mut receiver = OneViewReceiver::new(host, 0);
        let file = test_file(4, SEALS);
        for serial in 1..=2 {
            let frame = Notice {
                serial,
                sequence: serial,
                ..notice()
            };
            raw_packet(&helper, &frame.encode(false), &[&file]);
        }
        receiver.drain().unwrap();
        let third = Notice {
            serial: 3,
            sequence: 3,
            ..notice()
        };
        raw_packet(&helper, &third.encode(false), &[&file]);
        assert!(matches!(
            receiver.drain(),
            Err(WebError::Limit("frame credit exceeded"))
        ));
        assert_eq!(receiver.inbox.frames, 2);
    }

    #[test]
    fn packet_for_a_closed_view_is_dropped_and_for_an_unissued_view_rejected() {
        let (host, helper) = pair().unwrap();
        let mut channel = FrameChannel::new(host);
        let instance = CefInstanceId::fresh().unwrap();
        // View 1 was issued and closed; view 2 is the open, last issued view.
        let mut open = FrameReceiver::with_identity(0, instance, second_view(), 1);
        let file = test_file(4, SEALS);
        let pending = DocumentPending {
            view: CefViewId::FIRST,
            epoch: 0,
            generation: 1,
            document: 1,
            properties: 0,
        };
        raw_packet(&helper, &pending.encode(), &[]);
        raw_packet(&helper, &notice().encode(false), &[&file]);
        raw_packet(
            &helper,
            &DocumentPending {
                view: second_view(),
                ..pending
            }
            .encode(),
            &[],
        );
        channel.drain([&mut open], second_view()).unwrap();
        assert_eq!(open.inbox.records.len(), 1, "only view 2's record is kept");
        assert!(!channel.unread());

        let unissued = DocumentPending {
            view: second_view().next().unwrap(),
            ..pending
        };
        raw_packet(&helper, &unissued.encode(), &[]);
        assert!(matches!(
            channel.drain([&mut open], second_view()),
            Err(WebError::Limit("frame record for an unissued view"))
        ));
    }

    #[test]
    fn ack_for_a_closed_view_is_dropped_by_the_sender_channel() {
        let (host, helper) = pair().unwrap();
        let publish = PublishChannel::new(helper);
        let receiver = FrameChannel::new(host);
        let mut open = FrameSender::new(second_view(), 0);
        open.begin(header(1, 1, 1, 1), vec![5; 4]).unwrap();
        while open.published_sequence() != Some(1) {
            open.tick(&publish).unwrap();
        }
        assert!(open.has_credit());
        let in_flight = match open.slots[0] {
            Slot::InFlight { notice, .. } => notice,
            _ => panic!("view 2 publication in flight"),
        };
        // An ACK of closed view 1 arrives before view 2's own ACK.
        assert!(
            receiver
                .send_ack(Notice {
                    view: CefViewId::FIRST,
                    ..in_flight
                })
                .unwrap()
        );
        assert!(receiver.send_ack(in_flight).unwrap());
        publish
            .dispatch_acks(&mut [&mut open], second_view())
            .unwrap();
        assert!(matches!(open.slots[0], Slot::Free));

        assert!(
            receiver
                .send_ack(Notice {
                    view: second_view().next().unwrap(),
                    ..in_flight
                })
                .unwrap()
        );
        assert!(matches!(
            publish.dispatch_acks(&mut [&mut open], second_view()),
            Err(WebError::Limit("frame ACK for an unissued view"))
        ));
    }

    #[test]
    fn waiting_is_per_view() {
        let mut views = TwoViews::new(0);
        views.publish(0, header(2, 2, 1, 1), 1);
        // Unread records wait in the channel and make no view waiting.
        assert!(views.channel.unread());
        assert!(!views.receivers[0].update_waiting());
        assert!(!views.receivers[1].update_waiting());
        views.drain().unwrap();
        assert!(!views.channel.unread());
        assert!(views.receivers[0].update_waiting());
        assert!(views.receivers[0].needs_service());
        assert!(!views.receivers[1].update_waiting());
        assert!(!views.receivers[1].needs_service());
        let paint = views.complete(0);
        assert!(!views.receivers[0].update_waiting());
        views.recycle(0, paint);
        assert!(!views.receivers[0].needs_service());
    }

    #[test]
    fn record_rejects_zero_view_and_nonzero_reserved_bytes() {
        let frame = Notice {
            view: second_view(),
            ..notice()
        };
        let pending = DocumentPending {
            view: second_view(),
            epoch: 0,
            generation: 1,
            document: 1,
            properties: 0,
        };
        let activation = ActivationPending {
            document: pending,
            floor: 3,
        };
        let records = [
            frame.encode(false),
            frame.encode(true),
            pending.encode(),
            activation.encode(),
        ];
        let decode = |kind: usize, bytes: [u8; NOTICE_BYTES]| match kind {
            0 => Notice::decode(bytes, false).map(|notice| notice.view),
            1 => Notice::decode(bytes, true).map(|notice| notice.view),
            2 => DocumentPending::decode(bytes).map(|pending| pending.view),
            _ => ActivationPending::decode(bytes).map(|pending| pending.document.view),
        };
        assert_eq!(NOTICE_BYTES, 120);
        for (kind, bytes) in records.into_iter().enumerate() {
            assert_eq!(&bytes[VIEW_AT..VIEW_AT + 4], &2u32.to_le_bytes());
            assert_eq!(decode(kind, bytes).unwrap(), second_view());
            let mut zero = bytes;
            zero[VIEW_AT..VIEW_AT + 4].fill(0);
            assert!(
                matches!(
                    decode(kind, zero),
                    Err(WebError::Limit("CEF message addresses view 0"))
                ),
                "record {kind} with view 0"
            );
            for at in VIEW_AT + 4..NOTICE_BYTES {
                let mut reserved = bytes;
                reserved[at] = 1;
                assert!(
                    matches!(
                        decode(kind, reserved),
                        Err(WebError::Limit(
                            "CEF frame record reserved bytes are not zero"
                        ))
                    ),
                    "record {kind} reserved byte {at}"
                );
            }
        }
    }
}
