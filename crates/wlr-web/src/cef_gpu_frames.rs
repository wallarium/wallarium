//! Synchronous copy requests from the Linux CEF browser process to its host.

use std::{
    fmt,
    fs::File,
    io::{IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    net,
};

use crate::{
    CefViewId, WebError,
    cef_ipc::{MAX_VIEWS, frame_bytes},
};

/// GPU slots for two outstanding publications, the pending paint and the held paint.
pub const SLOTS: u32 = 4;
pub(crate) const BGRA_8888: u32 = 1; // cef_color_type_t_CEF_COLOR_TYPE_BGRA_8888
pub(crate) const PATH_ARG: &str = "--wlr-frame-path=gpu";
pub(crate) const FD_ARG: &str = "--wlr-gpu-frame-fd=";
const MODIFIERS_ARG: &str = "--wlr-frame-modifiers=";
/// More layouts than any driver offers for one format.
const MAX_MODIFIERS: usize = 256;
pub(crate) const WAYLAND_DIR: &str = "/tmp/wlr-wayland";
pub(crate) const WAYLAND_SOCKET: &str = "/tmp/wlr-wayland/wayland-0";
pub(crate) const FAILURE_EXIT_CODE: u8 = 86;
pub(crate) const PROTOCOL_EXIT_CODE: u8 = 1;
pub(crate) const FAILURE_PREFIX: &str = "DMA-BUF path failed: ";
/// How long the helper waits for the host's reply. The browser's buffer must not go
/// back before it, so a late copy holds the browser, which paints nothing meanwhile,
/// and the path stays. Longer than the host's own wait for the GPU: a live host
/// answers first. Shorter than the 3 s a pause may take to settle and the 5 s of UI
/// silence the host allows.
const COPY_TIMEOUT: Duration = Duration::from_millis(2500);
/// A copy slower than this is reported: the machine or its GPU is overloaded.
pub(crate) const SLOW_COPY: Duration = Duration::from_millis(250);
const REQUEST_BYTES: usize = 64;
const REPLY_BYTES: usize = 16;
const SEQUENCE_MASK: u64 = u64::MAX >> 3;

pub(crate) fn failure(reason: impl fmt::Display) -> WebError {
    WebError::Browser(format!("{FAILURE_PREFIX}{reason}"))
}

pub(crate) fn failure_reason(error: &WebError) -> Option<&str> {
    match error {
        WebError::Browser(message) => message.strip_prefix(FAILURE_PREFIX),
        _ => None,
    }
}

pub(crate) fn exit_failure() -> WebError {
    failure(format_args!("helper exit code {FAILURE_EXIT_CODE}"))
}

/// The DRM modifiers a frame may have: the browser's GPU renders into them and the
/// host copies from them. The helper offers them to the browser and refuses others.
/// Never empty: without a common layout there is no DMA-BUF path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrameModifiers(Vec<u64>);

impl FrameModifiers {
    /// # Errors
    /// [`WebError::Limit`] for no modifiers or more than the helper accepts.
    pub(crate) fn new(modifiers: Vec<u64>) -> Result<Self, WebError> {
        if modifiers.is_empty() || modifiers.len() > MAX_MODIFIERS {
            return Err(WebError::Limit("invalid number of DMA-BUF frame modifiers"));
        }
        Ok(Self(modifiers))
    }
    pub(crate) fn admits(&self, modifier: u64) -> bool {
        self.0.contains(&modifier)
    }
    pub(crate) fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.iter().copied()
    }
    /// The helper argument [`Self::from_arguments`] reads.
    pub(crate) fn argument(&self) -> String {
        let list: Vec<String> = self.0.iter().map(|value| format!("{value:x}")).collect();
        format!("{MODIFIERS_ARG}{}", list.join(","))
    }
    /// # Errors
    /// [`WebError::Limit`] when the argument is absent, empty or malformed.
    pub(crate) fn from_arguments(arguments: &[String]) -> Result<Self, WebError> {
        arguments
            .iter()
            .find_map(|argument| argument.strip_prefix(MODIFIERS_ARG))
            .and_then(|list| {
                list.split(',')
                    .map(|value| u64::from_str_radix(value, 16).ok())
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or(WebError::Limit("invalid DMA-BUF frame modifiers"))
            .and_then(Self::new)
    }
}

/// One plane of a BGRA8 DMA-BUF borrowed for a synchronous copy.
#[derive(Clone, Copy, Debug)]
pub struct GpuFrame<'a> {
    /// Physical dimensions in pixels.
    pub extent: [u32; 2],
    /// Row pitch in bytes.
    pub stride: u32,
    /// Plane offset in bytes.
    pub offset: u32,
    /// DRM modifier; the sink refuses one its device cannot copy from.
    pub modifier: u64,
    /// Descriptor for the CEF-owned source buffer.
    pub fd: BorrowedFd<'a>,
}

/// Outcome of a GPU frame copy that did not publish a slot.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GpuFrameError {
    /// The sink skipped the copy and left the destination untouched.
    #[error("gpu not bound")]
    Skip,
    /// The accelerated path failed and must be retired.
    #[error("{0}")]
    Failed(String),
}

/// Copies CEF frames into host-owned GPU slots on the session's copy worker.
///
/// Slots belong to a view: each view of an instance has its own [`SLOTS`] slots and
/// its own frame extent, and at most [`crate::CEF_MAX_VIEWS`] views hold slots at once.
pub trait GpuFrameSink: Send + Sync {
    /// Copy into `slot` of `view` and wait for the GPU submission before returning
    /// success.
    ///
    /// Called on the copy worker, one copy at a time per instance. The first copy
    /// of a view may set up its slots. A view's frame extent changes only when no
    /// slot of that view is leased to the presenter; other views keep their slots.
    /// The source is leased for this call. Cached imports must only be read during
    /// a new lease for that buffer. Use bounded GPU waits so retirement can join the worker.
    ///
    /// # Errors
    /// Return [`GpuFrameError::Skip`] only if the destination is untouched and the
    /// producer can reuse the source. [`GpuFrameError::Failed`] terminates the
    /// browser session to prevent source reuse when copy completion is uncertain.
    fn copy_in(
        &self,
        view: CefViewId,
        slot: usize,
        frame: GpuFrame<'_>,
    ) -> Result<(), GpuFrameError>;

    /// The browser of the closed `view` is gone: free its slots.
    ///
    /// Called once per closed view, on the session's thread, after every copy of
    /// that view has returned and after its last paint went back to the session;
    /// no copy of `view` follows. Slots of other views stay, and their copies may
    /// run concurrently.
    fn release_view(&self, view: CefViewId);

    /// The browser of `view` confirmed a pause and dropped its capture buffers; a
    /// resumed one allocates others. Forget the sources kept for that view.
    ///
    /// Called on the session's thread. The confirmation leaves the helper's UI
    /// thread, where the view's copies run synchronously, so each of them has
    /// returned. The slots stay: the presenter may still show their frames.
    fn forget_sources(&self, view: CefViewId);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) view: CefViewId,
    pub(crate) slot: u32,
    pub(crate) extent: [u32; 2],
    pub(crate) stride: u32,
    pub(crate) offset: u32,
    pub(crate) plane_count: u32,
    pub(crate) format: u32,
    pub(crate) modifier: u64,
    pub(crate) generation: u64,
    pub(crate) sequence: u64,
}

impl Request {
    fn encode(self) -> [u8; REQUEST_BYTES] {
        let mut bytes = [0; REQUEST_BYTES];
        bytes[..8].copy_from_slice(b"WLGPUF04");
        for (offset, value) in [
            (8, self.slot),
            (12, self.extent[0]),
            (16, self.extent[1]),
            (20, self.stride),
            (24, self.offset),
            (28, self.plane_count),
            (32, self.format),
        ] {
            bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        for (offset, value) in [
            (36, self.modifier),
            (44, self.generation),
            (52, self.sequence),
        ] {
            bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        bytes[60..].copy_from_slice(&self.view.get().to_le_bytes());
        bytes
    }

    fn decode(bytes: [u8; REQUEST_BYTES], fds: usize) -> Result<Self, &'static str> {
        if !bytes.starts_with(b"WLGPUF04") || fds != 1 {
            return Err("invalid DMA-BUF request envelope");
        }
        let u32_at = |offset: usize| {
            u32::from_le_bytes(
                bytes[offset..offset + 4]
                    .try_into()
                    .expect("fixed field size"),
            )
        };
        let u64_at = |offset: usize| {
            u64::from_le_bytes(
                bytes[offset..offset + 8]
                    .try_into()
                    .expect("fixed field size"),
            )
        };
        Ok(Self {
            view: CefViewId::from_wire(u32_at(60)).ok_or("invalid DMA-BUF request envelope")?,
            slot: u32_at(8),
            extent: [u32_at(12), u32_at(16)],
            stride: u32_at(20),
            offset: u32_at(24),
            plane_count: u32_at(28),
            format: u32_at(32),
            modifier: u64_at(36),
            generation: u64_at(44),
            sequence: u64_at(52),
        })
    }

    pub(crate) fn validate(self) -> Result<(), &'static str> {
        let [width, height] = self.extent;
        frame_bytes(width, height).map_err(|_| "DMA-BUF extent exceeds the paint budget")?;
        let row = width * 4;
        if self.slot >= SLOTS
            || self.plane_count != 1
            || self.format != BGRA_8888
            || self.stride < row
            || self.sequence == 0
            || self.sequence > SEQUENCE_MASK
            || self.generation == 0
            || self
                .stride
                .checked_mul(height - 1)
                .and_then(|tail| self.offset.checked_add(tail))
                .and_then(|start| start.checked_add(row))
                .is_none()
        {
            return Err("invalid DMA-BUF frame layout or identity");
        }
        Ok(())
    }
}

// The upper three bits encode status. Lease-releasing replies echo the request
// sequence. A protocol violation terminates the channel even without a token.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
enum ReplyCode {
    Copied = 0,
    Skipped = 1 << 61,
    Refused = 2 << 61,
    ProtocolViolation = 3 << 61,
    SkippedViewport = 4 << 61,
}

fn reply(sequence: u64, code: ReplyCode) -> [u8; REPLY_BYTES] {
    let mut bytes = [0; REPLY_BYTES];
    bytes[..8].copy_from_slice(b"WLGPUA03");
    bytes[8..].copy_from_slice(&((sequence & SEQUENCE_MASK) | code as u64).to_le_bytes());
    bytes
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CopyOutcome {
    Copied,
    Skipped,
    SkippedViewport,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyFault {
    Timeout,
    Transport,
    Refused,
    ProtocolViolation,
    Startup,
    /// The browser gave a frame it drew without a GPU.
    SoftwareFrame,
    PersistentReject(RejectReason),
}
impl CopyFault {
    pub(crate) fn encode(self) -> Option<u64> {
        Some(match self {
            Self::Timeout => 1,
            Self::Transport => 2,
            Self::Refused => 3,
            Self::Startup => 4,
            Self::PersistentReject(reason) => reason as u64,
            Self::SoftwareFrame => 13,
            // Status 9 reports only faults eligible for CPU fallback.
            Self::ProtocolViolation => return None,
        })
    }

    pub(crate) fn decode(code: u64) -> Option<Self> {
        match code {
            1 => Some(Self::Timeout),
            2 => Some(Self::Transport),
            3 => Some(Self::Refused),
            4 => Some(Self::Startup),
            5 => Some(Self::PersistentReject(RejectReason::View)),
            6 => Some(Self::PersistentReject(RejectReason::Abi)),
            7 => Some(Self::PersistentReject(RejectReason::Planes)),
            8 => Some(Self::PersistentReject(RejectReason::Format)),
            9 => Some(Self::PersistentReject(RejectReason::Modifier)),
            10 => Some(Self::PersistentReject(RejectReason::Layout)),
            11 => Some(Self::PersistentReject(RejectReason::Extent)),
            12 => Some(Self::PersistentReject(RejectReason::SinkStarting)),
            13 => Some(Self::SoftwareFrame),
            _ => None,
        }
    }
}
impl fmt::Display for CopyFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Timeout => "GPU copy acknowledgement timed out",
            Self::Transport => "GPU copy socket failed",
            Self::Refused => "host refused the GPU copy",
            Self::ProtocolViolation => "invalid DMA-BUF copy IPC",
            Self::Startup => "accelerated CEF startup failed",
            Self::SoftwareFrame => "the browser draws without a GPU",
            Self::PersistentReject(reason) => return write!(f, "persistent reject: {reason}"),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub(crate) enum RejectReason {
    View = 5,
    Abi = 6,
    Planes = 7,
    Format = 8,
    Modifier = 9,
    Layout = 10,
    Extent = 11,
    SinkStarting = 12,
}

impl fmt::Display for RejectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::View => "missing accelerated view paint",
            Self::Abi => "accelerated paint ABI size mismatch",
            Self::Planes => "expected one DMA-BUF plane",
            Self::Format => "unsupported DMA-BUF format",
            Self::Modifier => "unsupported DMA-BUF modifier",
            Self::Layout => "invalid DMA-BUF layout",
            Self::Extent => "DMA-BUF extent differs from viewport",
            Self::SinkStarting => "GPU sink is still starting",
        })
    }
}

fn send(socket: &File, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> Result<(), Errno> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut control = net::SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(net::SendAncillaryMessage::ScmRights(fds)) {
        return Err(Errno::INVAL);
    }
    let sent = net::sendmsg(
        socket,
        &[IoSlice::new(bytes)],
        &mut control,
        net::SendFlags::NOSIGNAL,
    )?;
    if sent != bytes.len() {
        return Err(Errno::IO);
    }
    Ok(())
}

fn receive<const N: usize>(socket: &File) -> Result<([u8; N], Option<OwnedFd>, usize), Errno> {
    let mut bytes = [0; N];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut control = net::RecvAncillaryBuffer::new(&mut space);
    let message = net::recvmsg(
        socket,
        &mut [IoSliceMut::new(&mut bytes)],
        &mut control,
        net::RecvFlags::CMSG_CLOEXEC,
    )?;
    // The ancillary buffer owns all received rights even on truncation.
    if message
        .flags
        .intersects(net::ReturnFlags::TRUNC | net::ReturnFlags::CTRUNC)
    {
        return Err(Errno::BADMSG);
    }
    let mut count = 0;
    let mut fd = None;
    for ancillary in control.drain() {
        let net::RecvAncillaryMessage::ScmRights(rights) = ancillary else {
            return Err(Errno::BADMSG);
        };
        for right in rights {
            count += 1;
            if fd.is_none() {
                fd = Some(right);
            }
        }
    }
    if message.bytes == N {
        Ok((bytes, fd, count))
    } else if message.bytes == 0 && count == 0 {
        Err(Errno::PIPE)
    } else {
        Err(Errno::BADMSG)
    }
}

pub(crate) fn copy(
    socket: &File,
    request: Request,
    fd: BorrowedFd<'_>,
) -> Result<CopyOutcome, CopyFault> {
    copy_by(socket, request, fd, Instant::now() + COPY_TIMEOUT)
}

fn copy_by(
    socket: &File,
    request: Request,
    fd: BorrowedFd<'_>,
    deadline: Instant,
) -> Result<CopyOutcome, CopyFault> {
    send(socket, &request.encode(), &[fd]).map_err(|_| CopyFault::Transport)?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CopyFault::Timeout);
        }
        let timeout = Timespec {
            tv_sec: remaining.as_secs().cast_signed(),
            tv_nsec: remaining.subsec_nanos().into(),
        };
        let mut watched = [PollFd::new(socket, PollFlags::IN)];
        match poll(&mut watched, Some(&timeout)) {
            Ok(0) => return Err(CopyFault::Timeout),
            Err(Errno::INTR) => continue,
            Err(_) => return Err(CopyFault::Transport),
            Ok(_) => {}
        }
        if Instant::now() >= deadline {
            return Err(CopyFault::Timeout);
        }
        match receive::<REPLY_BYTES>(socket) {
            Ok((bytes, _, 0)) if bytes == reply(request.sequence, ReplyCode::Copied) => {
                return Ok(CopyOutcome::Copied);
            }
            Ok((bytes, _, 0)) if bytes == reply(request.sequence, ReplyCode::Skipped) => {
                return Ok(CopyOutcome::Skipped);
            }
            Ok((bytes, _, 0)) if bytes == reply(request.sequence, ReplyCode::SkippedViewport) => {
                return Ok(CopyOutcome::SkippedViewport);
            }
            Ok((bytes, _, 0)) if bytes == reply(request.sequence, ReplyCode::Refused) => {
                return Err(CopyFault::Refused);
            }
            Ok((bytes, _, 0)) if bytes == reply(0, ReplyCode::ProtocolViolation) => {
                return Err(CopyFault::ProtocolViolation);
            }
            Err(Errno::INTR | Errno::AGAIN) if watched[0].revents().contains(PollFlags::IN) => {}
            Ok(_) | Err(Errno::BADMSG) => return Err(CopyFault::ProtocolViolation),
            Err(_) => return Err(CopyFault::Transport),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlotFrame {
    pub(crate) generation: u64,
    pub(crate) extent: [u32; 2],
    pub(crate) sequence: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotState {
    Helper(Option<SlotFrame>),
    Copying(Option<SlotFrame>),
    Published,
    Recycling,
}

#[derive(Debug, PartialEq, Eq)]
enum CopyAdmission {
    Copy,
    SkipViewport,
}

/// The slots of one view, shared by its frame receiver and the copy worker under
/// the lock of [`ViewSlotTables`]. The lock orders viewport changes, copy
/// admission/completion, publication and recycle ACKs. GPU work runs outside the
/// lock while its destination is marked Copying.
#[derive(Debug)]
pub(crate) struct SlotTable {
    viewport: (u64, [u32; 2]),
    slots: [SlotState; SLOTS as usize],
    copied_extent: Option<[u32; 2]>,
    last_copy: u64,
}

impl SlotTable {
    pub(crate) fn new(generation: u64, extent: [u32; 2]) -> Self {
        Self {
            viewport: (generation, extent),
            slots: [SlotState::Helper(None); SLOTS as usize],
            copied_extent: None,
            last_copy: 0,
        }
    }

    pub(crate) fn resize(&mut self, generation: u64, extent: [u32; 2]) {
        self.viewport = (generation, extent);
    }

    fn begin_copy(&mut self, request: Request) -> Result<CopyAdmission, &'static str> {
        request.validate()?;
        let index = request.slot as usize;
        let SlotState::Helper(previous) = self.slots[index] else {
            return Err("GPU copy slot is not owned by the helper");
        };
        if request.sequence <= self.last_copy {
            return Err("nonmonotonic GPU copy sequence");
        }
        let viewport = (request.generation, request.extent);
        if request.generation < self.viewport.0 {
            return Ok(CopyAdmission::SkipViewport);
        }
        if self.viewport != viewport {
            return Err("GPU copy does not match an authorized viewport");
        }
        let changes_extent = self
            .copied_extent
            .is_some_and(|extent| extent != request.extent);
        // An extent change can recreate every texture in the sink. Wait for
        // every host lease, including a recycle still waiting to send its ACK.
        if changes_extent
            && self
                .slots
                .iter()
                .any(|slot| !matches!(slot, SlotState::Helper(_)))
        {
            return Ok(CopyAdmission::SkipViewport);
        }
        // Other slots retain their old tokens so queued Notices can still be ACKed
        // after the sink replaces the textures for a new extent.
        self.slots[index] = SlotState::Copying(if changes_extent { None } else { previous });
        Ok(CopyAdmission::Copy)
    }

    /// A copy into one of the slots is admitted and not finished.
    fn copying(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| matches!(slot, SlotState::Copying(_)))
    }

    fn finish_copy(&mut self, request: Request, result: &Result<(), GpuFrameError>) {
        let state = &mut self.slots[request.slot as usize];
        let SlotState::Copying(previous) = *state else {
            unreachable!("a GPU copy must be admitted before it can finish");
        };
        let stamp = match result {
            Ok(()) => {
                self.last_copy = request.sequence;
                self.copied_extent = Some(request.extent);
                Some(SlotFrame {
                    generation: request.generation,
                    extent: request.extent,
                    sequence: request.sequence,
                })
            }
            // While copying, publication is blocked. A skip leaves the old
            // texture intact, so its unpublished token becomes valid again.
            Err(GpuFrameError::Skip) => previous,
            Err(GpuFrameError::Failed(_)) => None,
        };
        *state = SlotState::Helper(stamp);
    }

    /// Consumes the copy token. A stale Notice only waits for its ACK.
    pub(crate) fn accept_notice(&mut self, slot: u32, frame: SlotFrame) -> Result<(), WebError> {
        let state = self
            .slots
            .get_mut(slot as usize)
            .ok_or(WebError::Limit("GPU publication slot is out of range"))?;
        if *state != SlotState::Helper(Some(frame)) {
            return Err(WebError::Limit(
                "GPU publication does not match a completed copy",
            ));
        }
        *state = if frame.generation < self.viewport.0 {
            SlotState::Recycling
        } else {
            SlotState::Published
        };
        Ok(())
    }

    pub(crate) fn recycle(&mut self, slot: u32) {
        self.slots[slot as usize] = SlotState::Recycling;
    }

    pub(crate) fn ack(
        &mut self,
        slot: u32,
        send: impl FnOnce() -> Result<bool, WebError>,
    ) -> Result<bool, WebError> {
        // Return ownership before ACK becomes observable. The worker cannot
        // admit a copy until this lock is released. Backpressure keeps the
        // slot in recycle until the ACK actually goes out.
        let state = &mut self.slots[slot as usize];
        *state = SlotState::Helper(None);
        let sent = send();
        if !matches!(&sent, Ok(true)) {
            *state = SlotState::Recycling;
        }
        sent
    }
}

/// Whether copies of a view that has a slot table are admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewCopies {
    /// Open: its table admits copies.
    Open,
    /// The host sent `WLVX`: copies are skipped until the view-closed status
    /// removes the table.
    Closing,
}

#[derive(Debug)]
struct ViewSlots {
    view: CefViewId,
    copies: ViewCopies,
    table: SlotTable,
}

/// The slot tables of one instance's views under one lock, shared by the copy
/// worker and the views' frame receivers (decision `web/dmabuf-path-per-view`).
/// A view's table exists from before its `WLVC` until its view-closed status;
/// no other lock is taken while this one is held.
#[derive(Debug)]
pub(crate) struct ViewSlotTables {
    /// The highest view number issued: a copy for a higher one is a violation.
    last: CefViewId,
    views: Vec<ViewSlots>,
}

impl ViewSlotTables {
    /// The tables of a launched instance: the first view's, open.
    pub(crate) fn launched(generation: u64, extent: [u32; 2]) -> Self {
        let mut views = Vec::with_capacity(MAX_VIEWS);
        views.push(ViewSlots {
            view: CefViewId::FIRST,
            copies: ViewCopies::Open,
            table: SlotTable::new(generation, extent),
        });
        Self {
            last: CefViewId::FIRST,
            views,
        }
    }

    /// Opens the table of `view`, the number after the last issued one.
    pub(crate) fn create(
        &mut self,
        view: CefViewId,
        generation: u64,
        extent: [u32; 2],
    ) -> Result<(), WebError> {
        if view != self.last.next()? {
            return Err(WebError::Limit("GPU slot table created out of order"));
        }
        if self.views.len() >= MAX_VIEWS {
            return Err(WebError::Limit("GPU slot tables exceed the view limit"));
        }
        self.last = view;
        self.views.push(ViewSlots {
            view,
            copies: ViewCopies::Open,
            table: SlotTable::new(generation, extent),
        });
        Ok(())
    }

    /// The host closes `view`: its later copies are skipped.
    pub(crate) fn close(&mut self, view: CefViewId) -> Result<(), WebError> {
        let slots = self
            .views
            .iter_mut()
            .find(|slots| slots.view == view && slots.copies == ViewCopies::Open)
            .ok_or(WebError::Limit("GPU slot table of an open view is missing"))?;
        slots.copies = ViewCopies::Closing;
        Ok(())
    }

    /// Removes the table of the closed `view`. The helper reports a view closed only
    /// after the host answered its last copy, and the host answers after finishing
    /// the copy under this lock: a copy still in progress is a protocol violation,
    /// and the table stays.
    pub(crate) fn remove(&mut self, view: CefViewId) -> Result<(), WebError> {
        let at = self
            .views
            .iter()
            .position(|slots| slots.view == view)
            .ok_or(WebError::Limit(
                "GPU slot table of a closed view is missing",
            ))?;
        if self.views[at].table.copying() {
            return Err(WebError::Limit("GPU view closed during its copy"));
        }
        self.views.swap_remove(at);
        Ok(())
    }

    /// The table of `view`, while it has one.
    pub(crate) fn table(&mut self, view: CefViewId) -> Option<&mut SlotTable> {
        self.views
            .iter_mut()
            .find(|slots| slots.view == view)
            .map(|slots| &mut slots.table)
    }

    fn begin_copy(&mut self, request: Request) -> Result<CopyAdmission, &'static str> {
        if request.view > self.last {
            return Err("GPU copy for an unissued view");
        }
        match self
            .views
            .iter_mut()
            .find(|slots| slots.view == request.view)
        {
            Some(ViewSlots {
                copies: ViewCopies::Open,
                table,
                ..
            }) => table.begin_copy(request),
            // A closing or closed view's source goes back to CEF untouched.
            Some(ViewSlots {
                copies: ViewCopies::Closing,
                ..
            })
            | None => Ok(CopyAdmission::SkipViewport),
        }
    }

    fn finish_copy(&mut self, request: Request, result: &Result<(), GpuFrameError>) {
        self.table(request.view)
            .expect("a table with an admitted copy is never removed: remove refuses it")
            .finish_copy(request, result);
    }
}

/// The copy worker of one instance with the sink and the slot tables of its views.
pub(crate) struct CopyWorker {
    stop: File,
    worker: Option<JoinHandle<()>>,
    fault: Arc<Mutex<Option<CopyFailure>>>,
    sink: Arc<dyn GpuFrameSink>,
    tables: Arc<Mutex<ViewSlotTables>>,
}

impl fmt::Debug for CopyWorker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CopyWorker")
            .field("worker", &self.worker)
            .field("fault", &self.fault)
            .field("tables", &self.tables)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
enum CopyFailure {
    Refused(String),
    ProtocolViolation(&'static str),
}

impl CopyWorker {
    pub(crate) fn start(
        socket: File,
        sink: Arc<dyn GpuFrameSink>,
        tables: Arc<Mutex<ViewSlotTables>>,
    ) -> Result<Self, WebError> {
        let stop = socket.try_clone()?;
        let fault = Arc::new(Mutex::new(None));
        let worker_fault = Arc::clone(&fault);
        let worker_sink = Arc::clone(&sink);
        let worker_tables = Arc::clone(&tables);
        let worker = thread::Builder::new()
            .name("wlr-gpu-frames".into())
            .spawn(move || {
                while copy_one(&socket, worker_sink.as_ref(), &worker_tables, &worker_fault).is_ok()
                {
                }
            })?;
        Ok(Self {
            stop,
            worker: Some(worker),
            fault,
            sink,
            tables,
        })
    }

    /// The slot tables of the instance's views.
    pub(crate) fn tables(&self) -> &Arc<Mutex<ViewSlotTables>> {
        &self.tables
    }

    /// Opens the table of the created `view` before its `WLVC` can reach the helper,
    /// so no copy of it can arrive first.
    pub(crate) fn create_view(
        &self,
        view: CefViewId,
        generation: u64,
        extent: [u32; 2],
    ) -> Result<(), WebError> {
        self.lock_tables().create(view, generation, extent)
    }

    /// The host closes `view`: its copies are skipped from now on.
    pub(crate) fn close_view(&self, view: CefViewId) -> Result<(), WebError> {
        self.lock_tables().close(view)
    }

    /// The helper reports the browser of `view` gone. The helper writes that status
    /// on the turn of its UI thread, where the view's copies ran synchronously, so
    /// they all returned: the table goes and the sink frees the view's slots.
    ///
    /// # Errors
    /// `Limit` if a copy of `view` is still in progress or it has no table: the
    /// status violates the protocol, and nothing is freed.
    pub(crate) fn release_view(&self, view: CefViewId) -> Result<(), WebError> {
        self.lock_tables().remove(view)?;
        self.sink.release_view(view);
        Ok(())
    }

    /// The helper reports `view` paused: its browser dropped the capture buffers.
    pub(crate) fn forget_sources(&self, view: CefViewId) {
        self.sink.forget_sources(view);
    }

    fn lock_tables(&self) -> std::sync::MutexGuard<'_, ViewSlotTables> {
        self.tables
            .lock()
            .expect("GPU frame slot table mutex poisoned")
    }

    pub(crate) fn take_refusal(&self) -> Option<String> {
        let mut fault = self.fault.lock().expect("GPU copy fault mutex poisoned");
        if matches!(*fault, Some(CopyFailure::Refused(_)))
            && let Some(CopyFailure::Refused(reason)) = fault.take()
        {
            return Some(reason);
        }
        None
    }

    pub(crate) fn protocol_violation(&self) -> Option<WebError> {
        match *self.fault.lock().expect("GPU copy fault mutex poisoned") {
            Some(CopyFailure::ProtocolViolation(reason)) => Some(WebError::Limit(reason)),
            _ => None,
        }
    }
}

impl Drop for CopyWorker {
    fn drop(&mut self) {
        // A duplicate FD alone would keep the blocking poll alive. Shutdown wakes
        // it even while a wrapper process still holds the peer's socket.
        let _ = net::shutdown(&self.stop, net::Shutdown::Both);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn copy_one(
    socket: &File,
    sink: &dyn GpuFrameSink,
    slots: &Mutex<ViewSlotTables>,
    fault: &Mutex<Option<CopyFailure>>,
) -> Result<(), Errno> {
    let mut watched = [PollFd::new(socket, PollFlags::IN | PollFlags::RDHUP)];
    let packet = loop {
        match poll(&mut watched, None) {
            Err(Errno::INTR) => continue,
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        if !watched[0].revents().contains(PollFlags::IN) {
            return Err(Errno::PIPE);
        }
        match receive::<REQUEST_BYTES>(socket) {
            Err(Errno::INTR | Errno::AGAIN) => continue,
            Err(Errno::PIPE)
                if !watched[0]
                    .revents()
                    .intersects(PollFlags::HUP | PollFlags::RDHUP) =>
            {
                break Err("empty DMA-BUF request packet");
            }
            Err(Errno::BADMSG) => break Err("invalid DMA-BUF request packet"),
            result => break Ok(result?),
        }
    };
    let result = packet.and_then(|(bytes, fd, count)| {
        let request = Request::decode(bytes, count)?;
        let fd = fd.ok_or("missing DMA-BUF descriptor")?;
        if slots
            .lock()
            .expect("GPU frame slot table mutex poisoned")
            .begin_copy(request)?
            == CopyAdmission::SkipViewport
        {
            return Ok((request.sequence, ReplyCode::SkippedViewport));
        }
        let copy = || {
            sink.copy_in(
                request.view,
                request.slot as usize,
                GpuFrame {
                    extent: request.extent,
                    stride: request.stride,
                    offset: request.offset,
                    modifier: request.modifier,
                    fd: fd.as_fd(),
                },
            )
        };
        // Debug builds only: lets a live run exercise the CPU fallback.
        #[cfg(debug_assertions)]
        let result =
            if std::env::var_os("WLR_CEF_TEST_GPU_COPY").is_some_and(|value| value == "refuse") {
                Err(GpuFrameError::Failed("test fault: copy refused".into()))
            } else {
                copy()
            };
        #[cfg(not(debug_assertions))]
        let result = copy();
        slots
            .lock()
            .expect("GPU frame slot table mutex poisoned")
            .finish_copy(request, &result);
        let code = match result {
            Ok(()) => ReplyCode::Copied,
            Err(GpuFrameError::Skip) => ReplyCode::Skipped,
            Err(GpuFrameError::Failed(error)) => {
                *fault.lock().expect("GPU copy fault mutex poisoned") =
                    Some(CopyFailure::Refused(error));
                ReplyCode::Refused
            }
        };
        Ok((request.sequence, code))
    });
    let (sequence, code) = match result {
        Ok(reply) => reply,
        Err(error) => {
            // Latch the terminal outcome before the helper can act on the reply.
            *fault.lock().expect("GPU copy fault mutex poisoned") =
                Some(CopyFailure::ProtocolViolation(error));
            (0, ReplyCode::ProtocolViolation)
        }
    };
    let sent = send(socket, &reply(sequence, code), &[]);
    if code == ReplyCode::ProtocolViolation && sent.is_err() {
        let _ = net::shutdown(socket, net::Shutdown::Both);
    }
    sent?;
    match code {
        ReplyCode::Refused | ReplyCode::ProtocolViolation => Err(Errno::BADMSG),
        ReplyCode::Copied | ReplyCode::Skipped | ReplyCode::SkippedViewport => Ok(()),
    }
}

#[cfg(test)]
impl ViewSlotTables {
    /// Records a completed copy into `slot` of the first view at generation 1.
    pub(crate) fn record_fixture_copy(&mut self, slot: u32, extent: [u32; 2]) {
        let request = Request {
            view: CefViewId::FIRST,
            slot,
            extent,
            stride: extent[0] * 4,
            offset: 0,
            plane_count: 1,
            format: BGRA_8888,
            modifier: 0,
            generation: 1,
            sequence: 1,
        };
        assert_eq!(self.begin_copy(request), Ok(CopyAdmission::Copy));
        self.finish_copy(request, &Ok(()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cef_ipc::{MAX_HEIGHT, MAX_WIDTH};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn request() -> Request {
        Request {
            view: CefViewId::FIRST,
            slot: SLOTS - 1,
            extent: [7, 5],
            stride: 32,
            offset: 8,
            plane_count: 1,
            format: BGRA_8888,
            modifier: 0,
            generation: (3 << 32) | 1,
            sequence: 47,
        }
    }

    #[test]
    fn modifiers_reach_the_helper_and_admit_only_themselves() {
        let tiled = 0x0300_0000_0060_6010;
        let modifiers = FrameModifiers::new(vec![0, tiled]).unwrap();
        let argument = modifiers.argument();
        assert_eq!(argument, "--wlr-frame-modifiers=0,300000000606010");
        assert_eq!(
            FrameModifiers::from_arguments(&[argument]).unwrap(),
            modifiers
        );
        assert!(modifiers.admits(0) && modifiers.admits(tiled));
        assert!(!modifiers.admits(tiled + 1));
        for malformed in [
            vec![],
            vec![MODIFIERS_ARG.to_owned()],
            vec!["--wlr-frame-modifiers=0,".into()],
            vec!["--wlr-frame-modifiers=10000000000000000".into()],
            vec![format!(
                "{MODIFIERS_ARG}{}",
                vec!["0"; MAX_MODIFIERS + 1].join(",")
            )],
        ] {
            assert!(
                FrameModifiers::from_arguments(&malformed).is_err(),
                "{malformed:?}"
            );
        }
    }

    #[test]
    fn request_roundtrips_through_seqpacket_and_requires_one_cloexec_fd() {
        let (host, helper) = crate::cef_frames::pair().unwrap();
        let file = File::open("/dev/null").unwrap();
        let request = request();
        let wire = request.encode();
        assert_eq!(&wire[..8], b"WLGPUF04");
        assert_eq!(&wire[44..52], &request.generation.to_le_bytes());
        assert_eq!(&wire[52..60], &request.sequence.to_le_bytes());
        let rights = [file.as_fd(), file.as_fd()];
        for count in 0..=2 {
            send(&helper, &wire, &rights[..count]).unwrap();
            let (bytes, fd, received) = receive::<REQUEST_BYTES>(&host).unwrap();
            assert_eq!(received, count);
            if count == 1 {
                assert_eq!(Request::decode(bytes, received).unwrap(), request);
                let flags = rustix::io::fcntl_getfd(fd.unwrap()).unwrap();
                assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
            } else {
                assert!(Request::decode(bytes, received).is_err());
            }
        }
    }

    #[test]
    fn request_rejects_other_versions_reserved_bits_and_invalid_layouts() {
        let valid = request();
        for invalid in [
            Request {
                slot: SLOTS,
                ..valid
            },
            Request {
                plane_count: 0,
                ..valid
            },
            Request {
                plane_count: 2,
                ..valid
            },
            Request { format: 0, ..valid },
            Request {
                extent: [0, 5],
                ..valid
            },
            Request {
                extent: [7, 0],
                ..valid
            },
            Request {
                extent: [MAX_WIDTH + 1, 5],
                ..valid
            },
            Request {
                extent: [7, MAX_HEIGHT + 1],
                ..valid
            },
            Request {
                stride: 27,
                ..valid
            },
            Request {
                offset: u32::MAX - 20,
                ..valid
            },
            Request {
                stride: u32::MAX,
                ..valid
            },
            Request {
                generation: 0,
                ..valid
            },
            Request {
                sequence: SEQUENCE_MASK + 1,
                ..valid
            },
        ] {
            assert!(
                Request::decode(invalid.encode(), 1)
                    .and_then(Request::validate)
                    .is_err(),
                "{invalid:?}"
            );
        }
        for index in [0, 7] {
            let mut bytes = valid.encode();
            bytes[index] ^= 1;
            assert!(Request::decode(bytes, 1).is_err(), "byte {index}");
        }
    }

    #[test]
    fn request_carries_its_view_and_rejects_view_zero() {
        let view = CefViewId::FIRST.next().unwrap().next().unwrap();
        let request = Request { view, ..request() };
        let wire = request.encode();
        assert_eq!(&wire[60..], &3u32.to_le_bytes());
        assert_eq!(Request::decode(wire, 1).unwrap().view, view);
        let mut zero = wire;
        zero[60..].fill(0);
        assert_eq!(
            Request::decode(zero, 1),
            Err("invalid DMA-BUF request envelope")
        );
    }

    struct TestSink(bool);
    impl GpuFrameSink for TestSink {
        fn copy_in(
            &self,
            view: CefViewId,
            slot: usize,
            frame: GpuFrame<'_>,
        ) -> Result<(), GpuFrameError> {
            assert_eq!(view, CefViewId::FIRST);
            assert_eq!(slot, request().slot as usize);
            assert_eq!(frame.extent, [7, 5]);
            assert_eq!(frame.stride, 32);
            assert_eq!(frame.offset, 8);
            assert_eq!(frame.modifier, 0);
            assert!(rustix::fs::fstat(frame.fd).is_ok());
            if self.0 {
                Ok(())
            } else {
                Err(GpuFrameError::Failed("import refused".into()))
            }
        }
        fn release_view(&self, _: CefViewId) {
            unreachable!("no view closes");
        }
        fn forget_sources(&self, _: CefViewId) {
            unreachable!("no view pauses");
        }
    }

    #[test]
    fn copy_worker_replies_after_sink_result_and_stops_with_an_open_peer() {
        for copied in [true, false] {
            let (host, helper) = crate::cef_frames::pair().unwrap();
            let worker =
                CopyWorker::start(host, Arc::new(TestSink(copied)), slots(request())).unwrap();
            let file = File::open("/dev/null").unwrap();
            let outcome = copy(&helper, request(), file.as_fd());
            if copied {
                assert_eq!(outcome.unwrap(), CopyOutcome::Copied);
            } else {
                assert!(matches!(outcome, Err(CopyFault::Refused)));
                assert_eq!(worker.take_refusal().as_deref(), Some("import refused"));
                assert!(worker.protocol_violation().is_none());
            }
            drop(worker);
            drop(helper);
        }
    }

    /// Copies after a pause, as on a GPU busy with other work.
    #[derive(Debug)]
    struct LateSink(Duration);
    impl GpuFrameSink for LateSink {
        fn copy_in(&self, _: CefViewId, _: usize, _: GpuFrame<'_>) -> Result<(), GpuFrameError> {
            thread::sleep(self.0);
            Ok(())
        }
        fn release_view(&self, _: CefViewId) {}
        fn forget_sources(&self, _: CefViewId) {}
    }

    #[test]
    fn late_copy_is_a_copy_and_keeps_the_path() {
        let (host, helper) = crate::cef_frames::pair().unwrap();
        let request = request();
        let sink = Arc::new(LateSink(Duration::from_millis(400)));
        let worker = CopyWorker::start(host, sink, slots(request)).unwrap();
        let file = File::open("/dev/null").unwrap();
        assert_eq!(
            copy(&helper, request, file.as_fd()),
            Ok(CopyOutcome::Copied)
        );
        drop(worker);
    }

    #[test]
    fn silent_host_times_out_and_a_gone_host_fails_at_once() {
        let (host, helper) = crate::cef_frames::pair().unwrap();
        let file = File::open("/dev/null").unwrap();
        let soon = Instant::now() + Duration::from_millis(30);
        assert_eq!(
            copy_by(&helper, request(), file.as_fd(), soon),
            Err(CopyFault::Timeout)
        );
        drop(host);
        let started = Instant::now();
        assert_eq!(
            copy(&helper, request(), file.as_fd()),
            Err(CopyFault::Transport)
        );
        assert!(started.elapsed() < COPY_TIMEOUT / 2);
    }

    #[test]
    fn skipped_copy_keeps_the_worker_available_and_preserves_a_completed_copy() {
        #[derive(Default)]
        struct SkippingSink(AtomicUsize);
        impl GpuFrameSink for SkippingSink {
            fn copy_in(
                &self,
                _: CefViewId,
                _: usize,
                _: GpuFrame<'_>,
            ) -> Result<(), GpuFrameError> {
                match self.0.fetch_add(1, Ordering::Relaxed) {
                    0 | 2 => Err(GpuFrameError::Skip),
                    _ => Ok(()),
                }
            }
            fn release_view(&self, _: CefViewId) {
                unreachable!("no view closes");
            }
            fn forget_sources(&self, _: CefViewId) {
                unreachable!("no view pauses");
            }
        }

        let (host, helper) = crate::cef_frames::pair().unwrap();
        let request = request();
        let slots = slots(request);
        let worker =
            CopyWorker::start(host, Arc::new(SkippingSink::default()), Arc::clone(&slots)).unwrap();
        let file = File::open("/dev/null").unwrap();
        assert_eq!(
            copy(&helper, request, file.as_fd()).unwrap(),
            CopyOutcome::Skipped
        );
        assert_eq!(worker.take_refusal(), None);
        // A skip does not advance the helper's paint sequence.
        assert_eq!(
            copy(&helper, request, file.as_fd()).unwrap(),
            CopyOutcome::Copied
        );
        let next = Request {
            sequence: request.sequence + 1,
            ..request
        };
        assert_eq!(
            copy(&helper, next, file.as_fd()).unwrap(),
            CopyOutcome::Skipped
        );
        let mut tables = slots.lock().unwrap();
        let slots = first(&mut tables);
        let stamp = SlotFrame {
            generation: request.generation,
            extent: request.extent,
            sequence: request.sequence,
        };
        assert!(
            slots
                .accept_notice(
                    next.slot,
                    SlotFrame {
                        sequence: next.sequence,
                        ..stamp
                    }
                )
                .is_err()
        );
        slots.accept_notice(request.slot, stamp).unwrap();
    }

    fn slots(request: Request) -> Arc<Mutex<ViewSlotTables>> {
        Arc::new(Mutex::new(ViewSlotTables::launched(
            request.generation,
            request.extent,
        )))
    }

    fn first(tables: &mut ViewSlotTables) -> &mut SlotTable {
        tables.table(CefViewId::FIRST).unwrap()
    }

    #[derive(Default)]
    struct CountingSink(AtomicUsize);
    impl GpuFrameSink for CountingSink {
        fn copy_in(&self, _: CefViewId, _: usize, _: GpuFrame<'_>) -> Result<(), GpuFrameError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn release_view(&self, _: CefViewId) {
            unreachable!("no view closes");
        }
        fn forget_sources(&self, _: CefViewId) {
            unreachable!("no view pauses");
        }
    }

    #[test]
    fn copy_permission_rejects_held_slots_and_foreign_viewports_before_the_sink() {
        let request = request();
        let file = File::open("/dev/null").unwrap();
        for (published, candidate, violation) in [
            (
                true,
                Request {
                    sequence: request.sequence + 1,
                    ..request
                },
                "GPU copy slot is not owned by the helper",
            ),
            (
                false,
                Request {
                    generation: request.generation + 1,
                    ..request
                },
                "GPU copy does not match an authorized viewport",
            ),
            (
                false,
                Request {
                    extent: [6, 5],
                    ..request
                },
                "GPU copy does not match an authorized viewport",
            ),
        ] {
            let (host, helper) = crate::cef_frames::pair().unwrap();
            let slots = slots(request);
            let sink = Arc::new(CountingSink::default());
            let worker = CopyWorker::start(host, sink.clone(), Arc::clone(&slots)).unwrap();
            if published {
                assert_eq!(
                    copy(&helper, request, file.as_fd()).unwrap(),
                    CopyOutcome::Copied
                );
                first(&mut slots.lock().unwrap())
                    .accept_notice(
                        request.slot,
                        SlotFrame {
                            generation: request.generation,
                            extent: request.extent,
                            sequence: request.sequence,
                        },
                    )
                    .unwrap();
                // Ownership remains decisive even for an otherwise valid old request.
                first(&mut slots.lock().unwrap()).resize(request.generation + 1, [6, 5]);
            }
            assert_eq!(
                copy(&helper, candidate, file.as_fd()),
                Err(CopyFault::ProtocolViolation)
            );
            assert!(
                worker
                    .protocol_violation()
                    .unwrap()
                    .to_string()
                    .contains(violation)
            );
            assert_eq!(worker.take_refusal(), None);
            assert_eq!(sink.0.load(Ordering::Relaxed), usize::from(published));
        }
    }

    #[test]
    fn a_copy_for_a_superseded_viewport_is_skipped_before_touching_the_sink() {
        let (host, helper) = crate::cef_frames::pair().unwrap();
        let old = request();
        let intermediate = Request {
            generation: old.generation + 1,
            extent: [5, 5],
            ..old
        };
        let next = Request {
            generation: old.generation + 2,
            extent: [6, 5],
            ..old
        };
        let slots = slots(old);
        let sink = Arc::new(CountingSink::default());
        let worker = CopyWorker::start(host, sink.clone(), Arc::clone(&slots)).unwrap();
        let file = File::open("/dev/null").unwrap();
        {
            let mut tables = slots.lock().unwrap();
            let slots = first(&mut tables);
            slots.resize(intermediate.generation, intermediate.extent);
            slots.resize(next.generation, next.extent);
        }

        for stale in [old, intermediate] {
            assert_eq!(
                copy(&helper, stale, file.as_fd()),
                Ok(CopyOutcome::SkippedViewport)
            );
        }
        assert_eq!(sink.0.load(Ordering::Relaxed), 0);
        // A skip leaves the same sequence available for the next paint.
        assert_eq!(copy(&helper, next, file.as_fd()), Ok(CopyOutcome::Copied));
        assert_eq!(sink.0.load(Ordering::Relaxed), 1);
        assert_eq!(worker.take_refusal(), None);
        assert!(worker.protocol_violation().is_none());
    }

    #[test]
    fn a_recycle_waiting_for_its_ack_keeps_its_slot_and_extent_leased() {
        let request = request();
        let slots = slots(request);
        let mut tables = slots.lock().unwrap();
        let slots = first(&mut tables);
        slots.begin_copy(request).unwrap();
        slots.finish_copy(request, &Ok(()));
        slots
            .accept_notice(
                request.slot,
                SlotFrame {
                    generation: request.generation,
                    extent: request.extent,
                    sequence: request.sequence,
                },
            )
            .unwrap();
        let next = Request {
            slot: 0,
            generation: request.generation + 1,
            extent: [6, 5],
            sequence: request.sequence + 1,
            ..request
        };
        slots.resize(next.generation, next.extent);
        assert_eq!(slots.begin_copy(next).unwrap(), CopyAdmission::SkipViewport);
        slots.recycle(request.slot);
        assert!(!slots.ack(request.slot, || Ok(false)).unwrap());
        assert_eq!(slots.begin_copy(next).unwrap(), CopyAdmission::SkipViewport);
        assert!(slots.ack(request.slot, || Ok(true)).unwrap());
        assert_eq!(slots.begin_copy(next).unwrap(), CopyAdmission::Copy);
    }

    #[test]
    fn a_notice_cannot_lend_a_slot_whose_copy_was_replaced() {
        let request = request();
        let slots = slots(request);
        let mut tables = slots.lock().unwrap();
        let slots = first(&mut tables);
        slots.begin_copy(request).unwrap();
        slots.finish_copy(request, &Ok(()));
        let next = Request {
            sequence: request.sequence + 1,
            ..request
        };
        slots.begin_copy(next).unwrap();
        let stamp = SlotFrame {
            generation: request.generation,
            extent: request.extent,
            sequence: request.sequence,
        };
        assert!(slots.accept_notice(request.slot, stamp).is_err());
        slots.finish_copy(next, &Ok(()));
        assert!(slots.accept_notice(request.slot, stamp).is_err());
        slots
            .accept_notice(
                next.slot,
                SlotFrame {
                    sequence: next.sequence,
                    ..stamp
                },
            )
            .unwrap();
    }

    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<(CefViewId, usize, [u32; 2])>>);
    impl GpuFrameSink for RecordingSink {
        fn copy_in(
            &self,
            view: CefViewId,
            slot: usize,
            frame: GpuFrame<'_>,
        ) -> Result<(), GpuFrameError> {
            self.0.lock().unwrap().push((view, slot, frame.extent));
            Ok(())
        }
        fn release_view(&self, _: CefViewId) {}
        fn forget_sources(&self, _: CefViewId) {}
    }

    fn view_request(view: CefViewId, slot: u32, extent: [u32; 2], sequence: u64) -> Request {
        Request {
            view,
            slot,
            extent,
            stride: extent[0] * 4,
            offset: 0,
            generation: 1,
            sequence,
            ..request()
        }
    }

    #[test]
    fn copies_land_in_the_slot_table_of_their_view() {
        let second = CefViewId::FIRST.next().unwrap();
        let (host, helper) = crate::cef_frames::pair().unwrap();
        let tables = Arc::new(Mutex::new(ViewSlotTables::launched(1, [7, 5])));
        tables.lock().unwrap().create(second, 1, [3, 9]).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let worker = CopyWorker::start(host, sink.clone(), Arc::clone(&tables)).unwrap();
        let file = File::open("/dev/null").unwrap();
        // Sequences are per view: both views copy their own first frame into slot 0.
        for request in [
            view_request(CefViewId::FIRST, 0, [7, 5], 1),
            view_request(second, 0, [3, 9], 1),
            view_request(second, 1, [3, 9], 2),
        ] {
            assert_eq!(
                copy(&helper, request, file.as_fd()),
                Ok(CopyOutcome::Copied)
            );
        }
        assert_eq!(
            *sink.0.lock().unwrap(),
            [
                (CefViewId::FIRST, 0, [7, 5]),
                (second, 0, [3, 9]),
                (second, 1, [3, 9]),
            ]
        );
        let stamp = |request: Request| SlotFrame {
            generation: request.generation,
            extent: request.extent,
            sequence: request.sequence,
        };
        // A copy of the first view does not match the second view's viewport.
        assert_eq!(
            copy(&helper, view_request(second, 2, [7, 5], 3), file.as_fd()),
            Err(CopyFault::ProtocolViolation)
        );
        drop(worker);

        let (host, helper) = crate::cef_frames::pair().unwrap();
        let tables = Arc::new(Mutex::new(ViewSlotTables::launched(1, [7, 5])));
        tables.lock().unwrap().create(second, 1, [3, 9]).unwrap();
        let sink = Arc::new(RecordingSink::default());
        let worker = CopyWorker::start(host, sink.clone(), Arc::clone(&tables)).unwrap();
        let first_copy = view_request(CefViewId::FIRST, 0, [7, 5], 1);
        for request in [first_copy, view_request(second, 0, [3, 9], 1)] {
            assert_eq!(
                copy(&helper, request, file.as_fd()),
                Ok(CopyOutcome::Copied)
            );
        }
        {
            let mut tables = tables.lock().unwrap();
            first(&mut tables)
                .accept_notice(first_copy.slot, stamp(first_copy))
                .unwrap();
            // The second view grows: the first view's lease and viewport stay.
            tables.table(second).unwrap().resize(2, [4, 9]);
        }
        // The extent change waits only for the second view's own leases.
        let grown = Request {
            generation: 2,
            ..view_request(second, 1, [4, 9], 2)
        };
        assert_eq!(copy(&helper, grown, file.as_fd()), Ok(CopyOutcome::Copied));
        let next_first = view_request(CefViewId::FIRST, 1, [7, 5], 2);
        assert_eq!(
            copy(&helper, next_first, file.as_fd()),
            Ok(CopyOutcome::Copied)
        );
        // The first view's published slot is still leased to the presenter.
        assert_eq!(
            copy(
                &helper,
                view_request(CefViewId::FIRST, 0, [7, 5], 3),
                file.as_fd()
            ),
            Err(CopyFault::ProtocolViolation)
        );
        assert!(matches!(
            worker.protocol_violation(),
            Some(WebError::Limit("GPU copy slot is not owned by the helper"))
        ));
        assert_eq!(
            *sink.0.lock().unwrap(),
            [
                (CefViewId::FIRST, 0, [7, 5]),
                (second, 0, [3, 9]),
                (second, 1, [4, 9]),
                (CefViewId::FIRST, 1, [7, 5]),
            ]
        );
    }

    #[test]
    fn copy_for_a_closing_or_closed_view_is_skipped_and_for_an_unissued_view_is_a_violation() {
        let second = CefViewId::FIRST.next().unwrap();
        let third = second.next().unwrap();
        let (host, helper) = crate::cef_frames::pair().unwrap();
        let tables = Arc::new(Mutex::new(ViewSlotTables::launched(1, [7, 5])));
        let sink = Arc::new(RecordingSink::default());
        let worker = CopyWorker::start(host, sink.clone(), Arc::clone(&tables)).unwrap();
        worker.create_view(second, 1, [3, 9]).unwrap();
        let file = File::open("/dev/null").unwrap();
        assert_eq!(
            copy(&helper, view_request(second, 0, [3, 9], 1), file.as_fd()),
            Ok(CopyOutcome::Copied)
        );
        worker.close_view(second).unwrap();
        assert_eq!(
            copy(&helper, view_request(second, 1, [3, 9], 2), file.as_fd()),
            Ok(CopyOutcome::SkippedViewport)
        );
        worker.release_view(second).unwrap();
        assert!(tables.lock().unwrap().table(second).is_none());
        assert_eq!(
            copy(&helper, view_request(second, 1, [3, 9], 2), file.as_fd()),
            Ok(CopyOutcome::SkippedViewport)
        );
        assert_eq!(
            copy(
                &helper,
                view_request(CefViewId::FIRST, 0, [7, 5], 1),
                file.as_fd()
            ),
            Ok(CopyOutcome::Copied)
        );
        assert_eq!(sink.0.lock().unwrap().len(), 2);
        assert!(worker.protocol_violation().is_none());
        assert_eq!(
            copy(&helper, view_request(third, 0, [3, 9], 1), file.as_fd()),
            Err(CopyFault::ProtocolViolation)
        );
        assert!(matches!(
            worker.protocol_violation(),
            Some(WebError::Limit("GPU copy for an unissued view"))
        ));
        assert_eq!(sink.0.lock().unwrap().len(), 2);
    }

    #[test]
    fn closing_a_view_during_its_copy_is_a_violation_and_keeps_the_table() {
        let second = CefViewId::FIRST.next().unwrap();
        let mut tables = ViewSlotTables::launched(1, [7, 5]);
        tables.create(second, 1, [3, 9]).unwrap();
        tables.close(second).unwrap();
        let mut copying = view_request(second, 0, [3, 9], 1);
        // Admitted before the close; the closing marker only skips later copies.
        assert_eq!(
            tables.table(second).unwrap().begin_copy(copying),
            Ok(CopyAdmission::Copy)
        );
        assert!(matches!(
            tables.remove(second),
            Err(WebError::Limit("GPU view closed during its copy"))
        ));
        assert!(tables.table(second).is_some());
        tables.finish_copy(copying, &Ok(()));
        tables.remove(second).unwrap();
        assert!(tables.table(second).is_none());
        copying.sequence += 1;
        assert_eq!(tables.begin_copy(copying), Ok(CopyAdmission::SkipViewport));
        assert!(matches!(
            tables.remove(second),
            Err(WebError::Limit(
                "GPU slot table of a closed view is missing"
            ))
        ));
    }
}
