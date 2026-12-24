use std::{
    ops::Deref,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use crate::{CefPageProblem, CefPageProblemKind, CefViewId, WebError};

pub(crate) const HEADER_BYTES: usize = 64;
/// Text of one page problem. With its header it is written to the status pipe at once.
pub(crate) const MAX_PROBLEM_BYTES: usize = crate::cef_page_problem::MAX_RECORD;
/// A status is a header, and a page problem has its text after it.
pub(crate) const MAX_STATUS_BYTES: usize = HEADER_BYTES + MAX_PROBLEM_BYTES;
/// `WLHB`, `WLGR` and `WLST`: signature, version 1, zeros. They address the instance.
pub(crate) const INSTANCE_CONTROL_BYTES: usize = 24;
/// `WLVP`: signature, view, CSS extent, generation, version, scale, zero.
pub(crate) const VIEWPORT_BYTES: usize = 36;
/// Messages addressing one view carry its number right after the signature.
pub(crate) const VIEW_ADDRESS_END: usize = 8;
/// `WLVC`: signature, view, CSS extent, scale, version, generation, property revision,
/// startup deadline.
pub(crate) const CREATE_VIEW_BYTES: usize = 48;
/// `WLVX`: signature, view, version, zero.
pub(crate) const CLOSE_VIEW_BYTES: usize = 16;
/// `WLSV`: signature, view.
pub(crate) const SOUND_VIEW_BYTES: usize = 8;
/// `WLFR`: signature, frames per second.
pub(crate) const FRAME_RATE_BYTES: usize = 8;
/// Views one instance holds at once (decision `web/browser-scope-limits-follow-views`).
pub const MAX_VIEWS: usize = 5;
pub(crate) const MAX_WIDTH: u32 = 8192;
pub(crate) const MAX_HEIGHT: u32 = 8192;
pub(crate) const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024 * 4;
const MAGIC: [u8; 8] = *b"WLCEF\0\0\x02";
const VERSION: u16 = 2;

/// A CEF paint copied into host-owned top-left BGRA8 bytes or a GPU slot.
/// RGB is encoded sRGB; this initial profile uses an opaque background and alpha.
#[derive(Debug)]
pub struct OwnedPaint {
    /// Actual viewport width.
    pub width: u32,
    /// Actual viewport height.
    pub height: u32,
    /// Bytes per row. GPU paints have stride zero.
    pub stride: usize,
    /// Immutable pixels. Check `gpu_slot()` before reading bytes. Return the
    /// paint with `CefViewMut::recycle_paint` after consumption.
    pub pixels: PaintPixels,
    /// Helper snapshot/callback time since initialization, not compositor PTS.
    /// Requeued ordinary snapshots retain their original time.
    pub timestamp: Duration,
    /// Monotonically increasing transport publication ordinal. Held ordinary pixels
    /// may receive a later ordinal while retaining their original timestamp.
    pub sequence: u64,
    /// Viewport generation assigned by the host.
    pub generation: u64,
}

impl OwnedPaint {
    /// Gives the host GPU slot while this paint's lease is held. Check this
    /// before reading pixels. GPU paints expose an empty byte slice.
    #[cfg(target_os = "linux")]
    pub fn gpu_slot(&self) -> Option<GpuSlot> {
        self.pixels.gpu_slot()
    }
    /// Exact capture-after-dispatch witness for these immutable pixels only.
    /// Ordinary paints and legacy diagnostic buffers return None.
    pub fn activation_receipt(&self) -> Option<crate::CefActivationReceipt> {
        self.pixels.lease.as_ref().and_then(|lease| {
            lease
                .activation
                .then(|| crate::CefActivationReceipt::copied(lease.identity, lease.id.sequence))
        })
    }
    /// Immutable project provenance from its private lease; mutable public headers
    /// cannot retag an accepted canvas. Unleased diagnostic buffers return None.
    pub fn source_identity(&self) -> Option<crate::CefFrameIdentity> {
        self.pixels.lease.as_ref().map(|lease| lease.identity)
    }
    /// Canvas region that differs from the last paint of this transport marked with
    /// [`OwnedPaint::mark_uploaded`]. Paints recycled without the mark keep their damage
    /// in the next paint. Diagnostic buffers and every base reset report `Full`.
    pub fn damage(&self) -> PaintDamage {
        self.pixels
            .lease
            .as_ref()
            .and_then(|lease| lease.damage)
            .map_or(PaintDamage::Full, |(base, [x, y, width, height])| {
                PaintDamage::Region {
                    base_sequence: base.get(),
                    x: x.into(),
                    y: y.into(),
                    width: width.into(),
                    height: height.into(),
                }
            })
    }
    /// Records that the consumer's texture now holds exactly these pixels, so the
    /// next paint's [`OwnedPaint::damage`] is relative to this one. Call only after a
    /// successful upload and before returning the paint with `recycle_paint`.
    pub fn mark_uploaded(&mut self) {
        if let Some(lease) = self.pixels.lease.as_mut() {
            lease.uploaded = true;
        }
    }
}

/// What changed in a leased canvas since the last paint marked uploaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaintDamage {
    /// The whole canvas must be uploaded: no uploaded base, or the base was reset.
    Full,
    /// Only this rectangle differs from the uploaded paint `base_sequence` of the same
    /// source identity; pixels outside it are bit-identical to that paint.
    Region {
        /// Sequence of the last paint marked uploaded.
        base_sequence: u64,
        /// Left edge in pixels.
        x: u32,
        /// Top edge in pixels.
        y: u32,
        /// Width in pixels, nonzero.
        width: u32,
        /// Height in pixels, nonzero.
        height: u32,
    },
}

/// A host GPU slot leased by an immutable paint.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuSlot {
    /// View whose slots the sink copied into.
    pub view: CefViewId,
    /// Index among the view's slots passed to the session's GPU frame sink.
    pub index: u32,
    /// Physical frame dimensions in pixels.
    pub extent: [u32; 2],
}

/// Immutable owned pixels. Transport-backed pixels carry an opaque canvas lease;
/// return their owning paint with `CefViewMut::recycle_paint` after consumption.
/// Dropping such a lease without returning it makes subsequent polling fail explicitly.
/// On Linux, check `gpu_slot()` before reading bytes. GPU paints dereference to an
/// empty slice.
#[derive(Debug)]
pub struct PaintPixels {
    storage: PaintStorage,
    pub(crate) lease: Option<PaintLease>,
}
#[derive(Debug, PartialEq)]
pub(crate) enum PaintStorage {
    Cpu(Vec<u8>),
    #[cfg(target_os = "linux")]
    Gpu(GpuSlot),
}
impl Deref for PaintPixels {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match &self.storage {
            PaintStorage::Cpu(bytes) => bytes,
            #[cfg(target_os = "linux")]
            PaintStorage::Gpu(_) => &[],
        }
    }
}
impl AsRef<[u8]> for PaintPixels {
    fn as_ref(&self) -> &[u8] {
        self
    }
}
impl From<Vec<u8>> for PaintPixels {
    /// Diagnostic pixels have no transport lease and cannot establish a receiver base.
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            storage: PaintStorage::Cpu(bytes),
            lease: None,
        }
    }
}
impl PartialEq for PaintPixels {
    fn eq(&self, other: &Self) -> bool {
        self.storage == other.storage
    }
}
impl PartialEq<Vec<u8>> for PaintPixels {
    fn eq(&self, other: &Vec<u8>) -> bool {
        self.as_ref() == other.as_slice()
    }
}
impl Drop for PaintPixels {
    fn drop(&mut self) {
        if let Some(lease) = &self.lease {
            lease.state.store(2, Ordering::Release);
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CanvasId {
    pub(crate) epoch: u64,
    pub(crate) generation: u64,
    pub(crate) sequence: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) document: u64,
    pub(crate) properties: u64,
}
impl CanvasId {
    /// Same canvas extent and content lineage; only the sequence may differ.
    pub(crate) fn same_canvas(self, other: Self) -> bool {
        Self {
            sequence: other.sequence,
            ..self
        } == other
    }
}
#[derive(Debug)]
pub(crate) struct PaintLease {
    pub(crate) state: Arc<AtomicU8>,
    pub(crate) id: CanvasId,
    pub(crate) identity: crate::CefFrameIdentity,
    // Exact marker only; identity and sequence already belong to this private lease.
    pub(crate) activation: bool,
    pub(crate) patch_base: bool,
    /// Uploaded base sequence and `[x, y, width, height]` changed since it; `None` is
    /// full damage. Compact (extent <= 8192) to keep `CefPoll` small.
    pub(crate) damage: Option<(std::num::NonZeroU64, [u16; 4])>,
    pub(crate) uploaded: bool,
}
impl PaintPixels {
    /// Host GPU slot with dimensions from the immutable lease.
    #[cfg(target_os = "linux")]
    pub fn gpu_slot(&self) -> Option<GpuSlot> {
        match self.storage {
            PaintStorage::Cpu(_) => None,
            PaintStorage::Gpu(slot) => Some(slot),
        }
    }
    pub(crate) fn leased(
        storage: PaintStorage,
        state: Arc<AtomicU8>,
        id: CanvasId,
        identity: crate::CefFrameIdentity,
    ) -> Self {
        Self {
            storage,
            lease: Some(PaintLease {
                state,
                id,
                identity,
                activation: false,
                patch_base: true,
                damage: None,
                uploaded: false,
            }),
        }
    }
    pub(crate) fn take_lease(mut self) -> (PaintStorage, Option<PaintLease>) {
        let storage = std::mem::replace(&mut self.storage, PaintStorage::Cpu(Vec::new()));
        (storage, self.lease.take())
    }
}

/// What a header carries; a view status carries the view it answers for, and
/// no other kind can name one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// 1: a BGRA paint.
    Frame,
    /// 2: the supervisor's resource scope is ready.
    ScopeReady,
    /// 3: helper UI heartbeat.
    Heartbeat,
    /// 4: a block of stereo PCM.
    Pcm,
    /// 6: a view's user-property acknowledgement.
    Properties(CefViewId),
    /// 7: a supervisor Closing or Final record.
    Supervisor,
    /// 8: a view's applied activity.
    Activity(CefViewId),
    /// 9: the GPU frame copy failed.
    #[cfg(target_os = "linux")]
    GpuFault,
    /// 10: the browser of a view the host closed is gone; its place is free.
    ViewClosed(CefViewId),
    /// 11: the renderer process of a view ended as CEF reports it (code in bytes
    /// 32..40); the helper stops cleanly.
    RendererTerminated(CefViewId, RendererTermination),
    /// 12: the view selected by `WLSV` sounds now; its PCM starts the epoch in
    /// `generation`.
    SoundMoved(CefViewId),
    /// 13: the page of a view lost its WebGL context and does not restore it.
    GraphicsLost(CefViewId),
    /// 14: the browser starts its GPU process for the `sequence`-th time: with the second
    /// one the first is gone.
    GpuLaunched,
    /// 15: a page has a problem (its kind in bytes 32..40), told in the UTF-8 record
    /// that follows the header: its place, if known, a line feed and its
    /// text; `sequence` is 1 when the words of the page are left out. The views of an
    /// instance show one project: no view is named.
    PageProblem(CefPageProblemKind),
}
impl Kind {
    /// The wire number of this kind.
    pub fn code(self) -> u16 {
        match self {
            Self::Frame => 1,
            Self::ScopeReady => 2,
            Self::Heartbeat => 3,
            Self::Pcm => 4,
            Self::Properties(_) => 6,
            Self::Supervisor => 7,
            Self::Activity(_) => 8,
            #[cfg(target_os = "linux")]
            Self::GpuFault => 9,
            Self::ViewClosed(_) => 10,
            Self::RendererTerminated(..) => 11,
            Self::SoundMoved(_) => 12,
            Self::GraphicsLost(_) => 13,
            Self::GpuLaunched => 14,
            Self::PageProblem(_) => 15,
        }
    }
    /// The view a view status answers for.
    pub fn view(self) -> Option<CefViewId> {
        match self {
            Self::Properties(view)
            | Self::Activity(view)
            | Self::ViewClosed(view)
            | Self::RendererTerminated(view, _)
            | Self::SoundMoved(view)
            | Self::GraphicsLost(view) => Some(view),
            _ => None,
        }
    }
    /// Reads the kind numbered `code` with the view field `view` (bytes 56..60) and
    /// the time field `nanos` (bytes 32..40): `None` for a number no kind has, a view
    /// status without its view or a renderer termination CEF 158 does not define.
    fn decode(code: u16, view: u32, nanos: u64) -> Option<Self> {
        let addressed = || CefViewId::from_wire(view);
        Some(match code {
            1 => Self::Frame,
            2 => Self::ScopeReady,
            3 => Self::Heartbeat,
            4 => Self::Pcm,
            6 => Self::Properties(addressed()?),
            7 => Self::Supervisor,
            8 => Self::Activity(addressed()?),
            #[cfg(target_os = "linux")]
            9 => Self::GpuFault,
            10 => Self::ViewClosed(addressed()?),
            11 => Self::RendererTerminated(addressed()?, RendererTermination::from_code(nanos)?),
            12 => Self::SoundMoved(addressed()?),
            13 => Self::GraphicsLost(addressed()?),
            14 => Self::GpuLaunched,
            15 => Self::PageProblem(CefPageProblemKind::from_code(nanos)?),
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Header {
    pub kind: Kind,
    pub generation: u64,
    pub sequence: u64,
    pub nanos: u64,
    pub width: u32,
    pub height: u32,
    pub payload: u32,
}
impl Header {
    pub fn encode(self) -> [u8; HEADER_BYTES] {
        let mut data = [0; HEADER_BYTES];
        data[..8].copy_from_slice(&MAGIC);
        data[8..10].copy_from_slice(&VERSION.to_le_bytes());
        data[10..12].copy_from_slice(&self.kind.code().to_le_bytes());
        data[12..16].copy_from_slice(&(HEADER_BYTES as u32).to_le_bytes());
        data[16..24].copy_from_slice(&self.generation.to_le_bytes());
        data[24..32].copy_from_slice(&self.sequence.to_le_bytes());
        data[32..40].copy_from_slice(&self.nanos.to_le_bytes());
        data[40..44].copy_from_slice(&self.width.to_le_bytes());
        data[44..48].copy_from_slice(&self.height.to_le_bytes());
        data[48..52].copy_from_slice(&(self.width * 4).to_le_bytes());
        data[52..56].copy_from_slice(&self.payload.to_le_bytes());
        match self.kind {
            Kind::Frame => {
                data[56..60].copy_from_slice(&1u32.to_le_bytes()); // BGRA8
                data[60..64].copy_from_slice(&0u32.to_le_bytes()); // opaque
            }
            Kind::Pcm => {
                data[48..52].copy_from_slice(&8u32.to_le_bytes()); // stereo frame bytes
                data[56..60].copy_from_slice(&2u32.to_le_bytes()); // f32 little-endian
                data[60..64].copy_from_slice(&2u32.to_le_bytes()); // two channels
            }
            kind => {
                if let Kind::RendererTerminated(_, termination) = kind {
                    data[32..40].copy_from_slice(&termination.code().to_le_bytes());
                }
                if let Kind::PageProblem(problem) = kind {
                    data[32..40].copy_from_slice(&problem.code().to_le_bytes());
                }
                if let Some(view) = kind.view() {
                    data[56..60].copy_from_slice(&view.get().to_le_bytes());
                }
            }
        }
        data
    }

    pub fn decode(data: &[u8; HEADER_BYTES]) -> Result<Self, WebError> {
        let u16_at = |offset| u16::from_le_bytes([data[offset], data[offset + 1]]);
        let u32_at = |offset| {
            u32::from_le_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ])
        };
        let u64_at = |offset: usize| {
            let mut value = [0; 8];
            value.copy_from_slice(&data[offset..offset + 8]);
            u64::from_le_bytes(value)
        };
        if data[..8] != MAGIC || u16_at(8) != VERSION || u32_at(12) != HEADER_BYTES as u32 {
            return Err(WebError::Browser(
                "invalid CEF IPC magic/version/header length".into(),
            ));
        }
        let invalid =
            || WebError::Browser("invalid CEF IPC message kind or control payload".into());
        let kind = Kind::decode(u16_at(10), u32_at(56), u64_at(32)).ok_or_else(invalid)?;
        let header = Self {
            kind,
            generation: u64_at(16),
            sequence: u64_at(24),
            nanos: u64_at(32),
            width: u32_at(40),
            height: u32_at(44),
            payload: u32_at(52),
        };
        match header.kind {
            Kind::Frame => {
                let expected = frame_bytes(header.width, header.height)?;
                if u32_at(48) != header.width * 4
                    || header.payload as usize != expected
                    || u32_at(56) != 1
                    || u32_at(60) != 0
                {
                    return Err(WebError::Browser(
                        "invalid CEF IPC frame stride/length/format/alpha".into(),
                    ));
                }
            }
            Kind::Pcm
                if header.width == 48000
                    && (1..=4096).contains(&header.height)
                    && header.payload == header.height * 8
                    && u32_at(48) == 8
                    && u32_at(56) == 2
                    && u32_at(60) == 2 => {}
            Kind::Activity(_)
                if header.payload == 0
                    && header.width == 0
                    && header.height <= 1
                    && header.sequence != 0
                    && u32_at(48) == 0
                    && u32_at(60) == 0 => {}
            Kind::Properties(_)
                if header.payload == 0
                    && header.width == 0
                    && header.height == 0
                    && header.generation != 0
                    && header.sequence != 0
                    && matches!(header.nanos, 1 | 2)
                    && u32_at(48) == 0
                    && u32_at(60) == 0 => {}
            Kind::ViewClosed(_) | Kind::GraphicsLost(_)
                if header.payload == 0
                    && header.width == 0
                    && header.height == 0
                    && header.generation == 0
                    && header.sequence == 0
                    && header.nanos == 0
                    && u32_at(48) == 0
                    && u32_at(60) == 0 => {}
            Kind::SoundMoved(_)
                if header.payload == 0
                    && header.width == 0
                    && header.height == 0
                    && header.generation != 0
                    && header.sequence == 0
                    && header.nanos == 0
                    && u32_at(48) == 0
                    && u32_at(60) == 0 => {}
            Kind::RendererTerminated(..)
                if header.payload == 0
                    && header.width == 0
                    && header.height == 0
                    && header.generation == 0
                    && header.sequence == 0
                    && u32_at(48) == 0
                    && u32_at(60) == 0 => {}
            Kind::GpuLaunched
                if header.payload == 0
                    && header.width == 0
                    && header.height == 0
                    && header.generation == 0
                    && header.sequence != 0
                    && header.nanos == 0
                    && u32_at(48) == 0
                    && u32_at(56) == 0
                    && u32_at(60) == 0 => {}
            Kind::PageProblem(_)
                if (1..=MAX_PROBLEM_BYTES).contains(&(header.payload as usize))
                    && header.width == 0
                    && header.height == 0
                    && header.generation == 0
                    && header.sequence <= 1
                    && u32_at(48) == 0
                    && u32_at(56) == 0
                    && u32_at(60) == 0 => {}
            Kind::Supervisor
                if header.payload == 0
                    && header.width == 0
                    && header.height == 0
                    && header.generation != 0
                    && header.generation <= u64::from(u32::MAX)
                    && u32_at(48) == 0
                    && u32_at(56) == 0
                    && u32_at(60) == 0 => {}
            #[cfg(target_os = "linux")]
            Kind::GpuFault
                if header.payload == 0
                    && header.width == 0
                    && header.height == 0
                    && header.generation == 0
                    && header.nanos == 0
                    && u32_at(48) == 0
                    && u32_at(56) == 0
                    && u32_at(60) == 0
                    && crate::cef_gpu_frames::CopyFault::decode(header.sequence).is_some() => {}
            Kind::ScopeReady | Kind::Heartbeat
                if header.payload == 0
                    && header.width == 0
                    && header.height == 0
                    && u32_at(56) == 0 => {}
            _ => return Err(invalid()),
        }
        Ok(header)
    }
}

pub(crate) fn frame_bytes(width: u32, height: u32) -> Result<usize, WebError> {
    if width == 0
        || height == 0
        || width > MAX_WIDTH
        || height > MAX_HEIGHT
        || u64::from(width) * u64::from(height) > 16 * 1024 * 1024
    {
        return Err(WebError::Limit(
            "CEF physical paint exceeds8192axis/16MiPixel budget",
        ));
    }
    Ok(width as usize * height as usize * 4)
}

/// Writes the number of the addressed view right after the signature.
pub(crate) fn put_view(message: &mut [u8], view: CefViewId) {
    put_view_field(message, 4, view);
}

/// Reads the number of the addressed view of a message at least
/// [`VIEW_ADDRESS_END`] bytes long.
pub(crate) fn view_at(message: &[u8]) -> Result<CefViewId, WebError> {
    view_field(message, 4)
}

/// Writes a view number as the `u32` LE field at `at`: the one encoding of a
/// view address in control messages and frame channel records.
pub(crate) fn put_view_field(message: &mut [u8], at: usize, view: CefViewId) {
    message[at..at + 4].copy_from_slice(&view.get().to_le_bytes());
}

/// Reads the view number field at `at`; zero is a protocol violation.
pub(crate) fn view_field(message: &[u8], at: usize) -> Result<CefViewId, WebError> {
    let mut value = [0; 4];
    value.copy_from_slice(&message[at..at + 4]);
    CefViewId::from_wire(u32::from_le_bytes(value))
        .ok_or(WebError::Limit("CEF message addresses view 0"))
}

// Routing is read only by the Linux CEF helper.
#[cfg(target_os = "linux")]
/// A host control that concerns the whole instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InstanceControl {
    /// `WLHB`: host liveness.
    Heartbeat,
    /// `WLAS`: audio spectrum levels shared by every view.
    Spectrum,
    /// `WLST`: stop the instance.
    Stop,
    /// `WLVC`: open the view numbered in the body.
    CreateView,
    /// `WLVX`: close the view numbered in the body.
    CloseView,
    /// `WLSV`: the view numbered in the body sounds from now on.
    SoundView,
    /// `WLFR`: every view paints at most this often from now on.
    FrameRate,
    /// `WLGR`: Chromium starts another GPU process.
    RestartGpu,
}

#[cfg(target_os = "linux")]
/// A host control that concerns one view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ViewControl {
    /// `WLVP`: scaled viewport.
    Viewport,
    /// `WLBA`: browser activity request.
    Activity,
    /// `WLPT`: pointer record.
    Pointer,
    /// `WLPR`: user property chunk.
    Properties,
    /// `WLMD`: media chunk.
    Media,
}

#[cfg(target_os = "linux")]
/// The addressee of the control at the head of the helper's buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Instance(InstanceControl),
    View(CefViewId, ViewControl),
}

#[cfg(target_os = "linux")]
/// Reads the addressee of the control at the head of `control`. `None` means the
/// signature or the view number has not fully arrived yet.
pub(crate) fn route(control: &[u8]) -> Result<Option<Route>, WebError> {
    let Some(magic) = control.first_chunk::<4>() else {
        return Ok(None);
    };
    let message = match magic {
        b"WLHB" => return Ok(Some(Route::Instance(InstanceControl::Heartbeat))),
        b"WLAS" => return Ok(Some(Route::Instance(InstanceControl::Spectrum))),
        b"WLST" => return Ok(Some(Route::Instance(InstanceControl::Stop))),
        b"WLVC" => return Ok(Some(Route::Instance(InstanceControl::CreateView))),
        b"WLVX" => return Ok(Some(Route::Instance(InstanceControl::CloseView))),
        b"WLSV" => return Ok(Some(Route::Instance(InstanceControl::SoundView))),
        b"WLFR" => return Ok(Some(Route::Instance(InstanceControl::FrameRate))),
        b"WLGR" => return Ok(Some(Route::Instance(InstanceControl::RestartGpu))),
        b"WLVP" => ViewControl::Viewport,
        b"WLBA" => ViewControl::Activity,
        b"WLPT" => ViewControl::Pointer,
        b"WLPR" => ViewControl::Properties,
        magic if magic == crate::cef_media_wire::MAGIC => ViewControl::Media,
        _ => return Err(WebError::Browser("invalid CEF control header".into())),
    };
    if control.len() < VIEW_ADDRESS_END {
        return Ok(None);
    }
    Ok(Some(Route::View(view_at(control)?, message)))
}

#[cfg(target_os = "linux")]
/// Length of the whole view message of kind `kind` at the head of `control`; `None`
/// until all of it has arrived. A view the helper no longer holds is skipped by it.
pub(crate) fn view_message_bytes(
    control: &[u8],
    kind: ViewControl,
) -> Result<Option<usize>, WebError> {
    let bytes = match kind {
        ViewControl::Viewport => VIEWPORT_BYTES,
        ViewControl::Activity => crate::cef_activity::CONTROL_BYTES,
        ViewControl::Pointer => crate::cef_pointer::BYTES,
        ViewControl::Properties => match crate::cef_property_wire::packet_bytes(control)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        },
        ViewControl::Media => match crate::cef_media_wire::packet_bytes(control)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        },
    };
    Ok((control.len() >= bytes).then_some(bytes))
}

/// `WLVC`: the host adds a view to the instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CreateView {
    pub view: CefViewId,
    pub viewport: crate::CefViewport,
    /// Viewport generation the page starts with.
    pub generation: u64,
    /// Property revision the page starts with.
    pub properties: u64,
    /// First-paint deadline on `CLOCK_MONOTONIC`, set by the host as for the first view's
    /// launch argument.
    pub startup_deadline: Duration,
}
impl CreateView {
    pub fn encode(self) -> [u8; CREATE_VIEW_BYTES] {
        let mut data = [0; CREATE_VIEW_BYTES];
        data[..4].copy_from_slice(b"WLVC");
        put_view(&mut data, self.view);
        data[8..12].copy_from_slice(&self.viewport.css_size()[0].to_le_bytes());
        data[12..16].copy_from_slice(&self.viewport.css_size()[1].to_le_bytes());
        data[16..20].copy_from_slice(&self.viewport.scale120().to_le_bytes());
        data[20..24].copy_from_slice(&1u32.to_le_bytes());
        data[24..32].copy_from_slice(&self.generation.to_le_bytes());
        data[32..40].copy_from_slice(&self.properties.to_le_bytes());
        data[40..48].copy_from_slice(&(self.startup_deadline.as_nanos() as u64).to_le_bytes());
        data
    }

    /// Reads the `WLVC` at the head of `control`; `None` until all of it has arrived.
    pub fn decode(control: &[u8]) -> Result<Option<Self>, WebError> {
        let Some(data) = control.first_chunk::<CREATE_VIEW_BYTES>() else {
            return Ok(None);
        };
        let u32_at =
            |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        let u64_at = |at: usize| {
            u64::from_le_bytes(data[at..at + 8].try_into().expect("fixed view creation"))
        };
        if &data[..4] != b"WLVC" || u32_at(20) != 1 || u64_at(40) == 0 {
            return Err(WebError::Limit("invalid CEF view creation control"));
        }
        let viewport = crate::CefViewport::new([u32_at(8), u32_at(12)], u32_at(16))
            .map_err(|_| WebError::Limit("invalid CEF view creation viewport"))?;
        Ok(Some(Self {
            view: view_at(data)?,
            viewport,
            generation: u64_at(24),
            properties: u64_at(32),
            startup_deadline: Duration::from_nanos(u64_at(40)),
        }))
    }
}

/// `WLVX`: the host closes a view of the instance.
pub(crate) fn close_view(view: CefViewId) -> [u8; CLOSE_VIEW_BYTES] {
    let mut data = [0; CLOSE_VIEW_BYTES];
    data[..4].copy_from_slice(b"WLVX");
    put_view(&mut data, view);
    data[8..12].copy_from_slice(&1u32.to_le_bytes());
    data
}

/// Reads the view a `WLVX` at the head of `control` closes; `None` until all of it
/// has arrived.
pub(crate) fn closed_view(control: &[u8]) -> Result<Option<CefViewId>, WebError> {
    let Some(data) = control.first_chunk::<CLOSE_VIEW_BYTES>() else {
        return Ok(None);
    };
    if &data[..4] != b"WLVX" || data[8..12] != 1u32.to_le_bytes() || data[12..] != [0; 4] {
        return Err(WebError::Limit("invalid CEF view close control"));
    }
    view_at(data).map(Some)
}

/// The status that a view closed by `WLVX` has released its place.
pub(crate) fn view_closed_status(view: CefViewId) -> Header {
    Header {
        kind: Kind::ViewClosed(view),
        generation: 0,
        sequence: 0,
        nanos: 0,
        width: 0,
        height: 0,
        payload: 0,
    }
}

/// `WLSV`: the host moves the sound of the instance to `view`.
pub(crate) fn sound_view(view: CefViewId) -> [u8; SOUND_VIEW_BYTES] {
    let mut data = [0; SOUND_VIEW_BYTES];
    data[..4].copy_from_slice(b"WLSV");
    put_view(&mut data, view);
    data
}

/// Reads the view a `WLSV` at the head of `control` moves the sound to; `None` until
/// all of it has arrived.
pub(crate) fn sounding_view(control: &[u8]) -> Result<Option<CefViewId>, WebError> {
    let Some(data) = control.first_chunk::<SOUND_VIEW_BYTES>() else {
        return Ok(None);
    };
    if &data[..4] != b"WLSV" {
        return Err(WebError::Limit("invalid CEF sound view control"));
    }
    view_at(data).map(Some)
}

/// `WLFR`: the browser paints at most `rate` frames per second.
pub(crate) fn frame_rate(rate: u32) -> [u8; FRAME_RATE_BYTES] {
    let mut data = [0; FRAME_RATE_BYTES];
    data[..4].copy_from_slice(b"WLFR");
    data[4..].copy_from_slice(&rate.to_le_bytes());
    data
}

/// Reads the rate of a `WLFR` at the head of `control`; `None` until all of it has
/// arrived.
#[cfg(target_os = "linux")]
pub(crate) fn requested_frame_rate(control: &[u8]) -> Result<Option<u32>, WebError> {
    let Some(data) = control.first_chunk::<FRAME_RATE_BYTES>() else {
        return Ok(None);
    };
    let [b'W', b'L', b'F', b'R', rate @ ..] = *data else {
        return Err(WebError::Limit("invalid CEF frame rate control"));
    };
    crate::cef_session::validate_frame_rate(u32::from_le_bytes(rate)).map(Some)
}

/// The status that the browser starts its GPU process for the `number`-th time.
pub(crate) fn gpu_launched_status(number: u32) -> Header {
    Header {
        kind: Kind::GpuLaunched,
        generation: 0,
        sequence: u64::from(number),
        nanos: 0,
        width: 0,
        height: 0,
        payload: 0,
    }
}

/// The status record of a problem of a page.
pub(crate) fn page_problem_status(problem: &CefPageProblem) -> Vec<u8> {
    let record = problem.record();
    let header = Header {
        kind: Kind::PageProblem(problem.kind()),
        generation: 0,
        sequence: u64::from(problem.is_without_words()),
        nanos: problem.kind().code(),
        width: 0,
        height: 0,
        payload: record.len() as u32,
    };
    [&header.encode(), record.as_bytes()].concat()
}

/// The problem told by the status `header` of `kind` and the `record` after it.
pub(crate) fn page_problem(
    kind: CefPageProblemKind,
    header: Header,
    record: &str,
) -> CefPageProblem {
    let problem = CefPageProblem::from_record(kind, record);
    if header.sequence == 1 {
        problem.without_words()
    } else {
        problem
    }
}

/// The length of the status record that begins with `start`: of its header until that is
/// complete.
pub(crate) fn status_length(start: &[u8]) -> Result<usize, WebError> {
    let Some(header) = start.first_chunk::<HEADER_BYTES>() else {
        return Ok(HEADER_BYTES);
    };
    let header = Header::decode(header)?;
    Ok(match header.kind {
        Kind::PageProblem(_) => HEADER_BYTES + header.payload as usize,
        _ => HEADER_BYTES,
    })
}

/// The status that the page of `view` lost its WebGL context for good.
pub(crate) fn graphics_lost_status(view: CefViewId) -> Header {
    Header {
        kind: Kind::GraphicsLost(view),
        generation: 0,
        sequence: 0,
        nanos: 0,
        width: 0,
        height: 0,
        payload: 0,
    }
}

/// The status that `view` sounds now and its PCM starts `epoch`.
pub(crate) fn sound_moved_status(view: CefViewId, epoch: u64) -> Header {
    Header {
        kind: Kind::SoundMoved(view),
        generation: epoch,
        sequence: 0,
        nanos: 0,
        width: 0,
        height: 0,
        payload: 0,
    }
}

/// Why the renderer of a view is of no more use: how CEF 158 reports that its
/// process ended (`cef_termination_status_t`), or what the helper found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(crate) enum RendererTermination {
    /// A non-zero exit status.
    Abnormal = 0,
    /// Killed, for example by a signal.
    Killed = 1,
    /// Crashed.
    Crashed = 2,
    /// Out of memory.
    OutOfMemory = 3,
    /// The process never launched.
    LaunchFailed = 4,
    /// The code integrity check failed.
    IntegrityFailure = 5,
    /// The page did not finish a pause or a resume. CEF has no such number.
    ActivityFailed = 6,
    /// The page owed an answer or a picture for too long. CEF has no such number.
    Unresponsive = 7,
}
impl RendererTermination {
    /// The termination CEF numbers `status`; `None` for a number CEF 158 does not have.
    pub(crate) fn from_cef(status: u32) -> Option<Self> {
        Self::from_code(status.into()).filter(|termination| *termination <= Self::IntegrityFailure)
    }
    fn from_code(code: u64) -> Option<Self> {
        Some(match code {
            0 => Self::Abnormal,
            1 => Self::Killed,
            2 => Self::Crashed,
            3 => Self::OutOfMemory,
            4 => Self::LaunchFailed,
            5 => Self::IntegrityFailure,
            6 => Self::ActivityFailed,
            7 => Self::Unresponsive,
            _ => return None,
        })
    }
    fn code(self) -> u64 {
        self as u64
    }
}
impl std::fmt::Display for RendererTermination {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Abnormal => "exited abnormally",
            Self::Killed => "was killed",
            Self::Crashed => "crashed",
            Self::OutOfMemory => "ran out of memory",
            Self::LaunchFailed => "failed to launch",
            Self::IntegrityFailure => "failed its integrity check",
            Self::ActivityFailed => "did not finish a pause or a resume",
            Self::Unresponsive => "stopped answering",
        })
    }
}

/// The status that the renderer of `view` ended as `termination`; the header's
/// `nanos` is the termination code it is encoded with.
pub(crate) fn renderer_terminated_status(
    view: CefViewId,
    termination: RendererTermination,
) -> Header {
    Header {
        kind: Kind::RendererTerminated(view, termination),
        generation: 0,
        sequence: 0,
        nanos: termination.code(),
        width: 0,
        height: 0,
        payload: 0,
    }
}

/// What a view number names in an instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ViewState {
    Open,
    /// Closed by `WLVX`, its browser not yet gone: messages for it are dropped and it
    /// still holds its place.
    Closing,
    /// Issued and closed since: its late messages are dropped.
    Closed,
    /// Never issued: a message for it is a protocol violation.
    Unissued,
}

/// The view numbers of one instance: the last one issued, the open ones and those
/// closing. Numbers are issued in order from [`CefViewId::FIRST`] and never reused; at
/// least one view is open, and open plus closing views are at most [`MAX_VIEWS`]: a
/// closing view keeps its place until its browser is gone, so no more browsers than
/// that ever live at once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ViewIds {
    last: CefViewId,
    open: Vec<CefViewId>,
    closing: Vec<CefViewId>,
}
impl ViewIds {
    /// The ids of a launched instance: its first view is open.
    pub fn launched() -> Self {
        let mut open = Vec::with_capacity(MAX_VIEWS);
        open.push(CefViewId::FIRST);
        Self {
            last: CefViewId::FIRST,
            open,
            closing: Vec::with_capacity(MAX_VIEWS),
        }
    }

    /// The highest number issued so far.
    pub fn last(&self) -> CefViewId {
        self.last
    }

    pub fn state(&self, view: CefViewId) -> ViewState {
        if self.open.contains(&view) {
            ViewState::Open
        } else if self.closing.contains(&view) {
            ViewState::Closing
        } else if view <= self.last {
            ViewState::Closed
        } else {
            ViewState::Unissued
        }
    }

    /// Open and closing views hold all [`MAX_VIEWS`] places.
    pub fn full(&self) -> bool {
        self.open.len() + self.closing.len() >= MAX_VIEWS
    }

    /// Issues `view`, which must be the number after the last issued one, while open and
    /// closing views hold fewer than [`MAX_VIEWS`] places.
    pub fn create(&mut self, view: CefViewId) -> Result<(), WebError> {
        if view != self.last.next()? {
            return Err(WebError::Limit("CEF view created out of order"));
        }
        if self.full() {
            return Err(WebError::Limit(
                "CEF instance already holds its maximum views",
            ));
        }
        self.last = view;
        self.open.push(view);
        Ok(())
    }

    /// Starts closing the open `view`; the last open view closes only with the instance.
    pub fn close(&mut self, view: CefViewId) -> Result<(), WebError> {
        match self.state(view) {
            ViewState::Unissued => Err(WebError::Limit("CEF close of an unissued view")),
            ViewState::Closing | ViewState::Closed => {
                Err(WebError::Limit("CEF close of a closed view"))
            }
            ViewState::Open if self.open.len() == 1 => {
                Err(WebError::Limit("CEF close of the last open view"))
            }
            ViewState::Open => {
                self.open.retain(|open| *open != view);
                self.closing.push(view);
                Ok(())
            }
        }
    }

    /// The browser of the closing `view` is gone: its place is free.
    pub fn released(&mut self, view: CefViewId) -> Result<(), WebError> {
        if self.state(view) != ViewState::Closing {
            return Err(WebError::Limit("CEF release of a view that is not closing"));
        }
        self.closing.retain(|closing| *closing != view);
        Ok(())
    }
}

pub(crate) fn viewport_control(
    view: CefViewId,
    viewport: crate::CefViewport,
    generation: u64,
) -> [u8; VIEWPORT_BYTES] {
    let mut data = [0; VIEWPORT_BYTES];
    data[..4].copy_from_slice(b"WLVP");
    put_view(&mut data, view);
    data[8..12].copy_from_slice(&viewport.css_size()[0].to_le_bytes());
    data[12..16].copy_from_slice(&viewport.css_size()[1].to_le_bytes());
    data[16..24].copy_from_slice(&generation.to_le_bytes());
    data[24..28].copy_from_slice(&2u32.to_le_bytes());
    data[28..32].copy_from_slice(&viewport.scale120().to_le_bytes());
    data
}

#[cfg(target_os = "linux")]
/// Reads the viewport and generation of the `WLVP` at the head of `control`;
/// `None` until all of it has arrived.
pub(crate) fn viewport_request(
    control: &[u8],
) -> Result<Option<(crate::CefViewport, u64)>, WebError> {
    let Some(data) = control.first_chunk::<VIEWPORT_BYTES>() else {
        return Ok(None);
    };
    let u32_at =
        |at: usize| u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
    let invalid = WebError::Limit("invalid scaled CEF viewport control");
    if &data[..4] != b"WLVP" || u32_at(24) != 2 || u32_at(32) != 0 {
        return Err(invalid);
    }
    let viewport =
        crate::CefViewport::new([u32_at(8), u32_at(12)], u32_at(28)).map_err(|_| invalid)?;
    let generation = u64::from_le_bytes(data[16..24].try_into().expect("fixed viewport control"));
    Ok(Some((viewport, generation)))
}

fn instance_control(magic: &[u8; 4]) -> [u8; INSTANCE_CONTROL_BYTES] {
    let mut data = [0; INSTANCE_CONTROL_BYTES];
    data[..4].copy_from_slice(magic);
    data[4..8].copy_from_slice(&1u32.to_le_bytes());
    data
}

/// `WLHB`: the host is alive.
pub(crate) fn heartbeat() -> [u8; INSTANCE_CONTROL_BYTES] {
    instance_control(b"WLHB")
}

/// `WLGR`: give back what the GPU process gathered by starting another.
pub(crate) fn restart_gpu() -> [u8; INSTANCE_CONTROL_BYTES] {
    instance_control(b"WLGR")
}

/// `WLST`: stop the instance and every view in it.
pub(crate) fn stop() -> [u8; INSTANCE_CONTROL_BYTES] {
    instance_control(b"WLST")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_frames_fail_before_payload_allocation() {
        let valid = Header {
            kind: Kind::Frame,
            generation: 3,
            sequence: 7,
            nanos: 123,
            width: 128,
            height: 96,
            payload: 128 * 96 * 4,
        }
        .encode();
        assert_eq!(Header::decode(&valid).expect("valid header").sequence, 7);
        for range in [0..8, 8..10, 12..16, 40..44, 48..52, 52..56, 56..60, 60..64] {
            let mut invalid = valid;
            invalid[range.clone()].fill(255);
            assert!(
                Header::decode(&invalid).is_err(),
                "corrupted field {range:?}"
            );
        }
    }

    #[test]
    fn pcm_header_rejects_wrong_rate_channels_format_and_oversized_blocks() {
        let valid = Header {
            kind: Kind::Pcm,
            generation: 1,
            sequence: 0,
            nanos: 0,
            width: 48000,
            height: 1024,
            payload: 8192,
        }
        .encode();
        assert_eq!(
            Header::decode(&valid).expect("stereo PCM header").payload,
            8192
        );
        for offset in [40, 44, 48, 52, 56, 60] {
            let mut corrupt = valid;
            corrupt[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
            assert!(
                Header::decode(&corrupt).is_err(),
                "reject PCM field {offset} before allocation"
            );
        }
        let oversized = Header {
            kind: Kind::Pcm,
            generation: 1,
            sequence: 0,
            nanos: 0,
            width: 48000,
            height: 4097,
            payload: 4097 * 8,
        }
        .encode();
        assert!(
            Header::decode(&oversized).is_err(),
            "CEF callback block cap enforced before allocation"
        );
    }

    #[cfg(target_os = "linux")]
    fn every_view_message(view: CefViewId) -> Vec<(ViewControl, Vec<u8>)> {
        let viewport = crate::CefViewport::new([320, 200], 120).unwrap();
        let mut activity = crate::cef_activity::Host::default();
        activity.request(crate::CefBrowserActivity::Paused);
        let activity = activity
            .pending_control(view, std::time::Instant::now())
            .unwrap()
            .unwrap();
        let pointer = crate::cef_pointer::Record {
            target: crate::cef_pointer::Target {
                epoch: 0,
                generation: 1,
                document: 1,
            },
            ordinal: 1,
            kind: 0,
            x: 1,
            y: 1,
            buttons: 0,
        }
        .encode(view);
        // Tests run in parallel threads of one process: each call owns its directory.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let project = std::env::temp_dir().join(format!(
            "wlr-ipc-view-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("project.json"),
            br#"{"type":"web","file":"index.html","general":{"properties":{"a":{"type":"bool","value":true}}}}"#,
        )
        .unwrap();
        let snapshot = wlr_content::load_project(&project)
            .unwrap()
            .property_snapshot()
            .unwrap();
        std::fs::remove_dir_all(&project).unwrap();
        let properties = std::sync::Arc::new(
            crate::cef_properties::UserProperties::from_snapshot(&snapshot).unwrap(),
        );
        let mut property = [0; crate::cef_property_wire::PACKET];
        let size =
            crate::cef_property_wire::Transfer::new(1, properties).packet(view, &mut property);
        let mut media = crate::cef_media_wire::Sender::default();
        media.offer(crate::CefMediaSnapshot::default()).unwrap();
        let mut media_packet = Vec::new();
        media
            .try_write(view, std::time::Instant::now(), true, &mut media_packet)
            .unwrap();
        vec![
            (
                ViewControl::Viewport,
                viewport_control(view, viewport, 2).to_vec(),
            ),
            (ViewControl::Activity, activity.to_vec()),
            (ViewControl::Pointer, pointer.to_vec()),
            (ViewControl::Properties, property[..size].to_vec()),
            (ViewControl::Media, media_packet),
        ]
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn view_address_round_trips_in_every_view_message() {
        for view in [CefViewId::FIRST, CefViewId::FIRST.next().unwrap()] {
            for (control, message) in every_view_message(view) {
                assert_eq!(
                    route(&message).unwrap(),
                    Some(Route::View(view, control)),
                    "{control:?}"
                );
                assert_eq!(
                    route(&message[..VIEW_ADDRESS_END - 1]).unwrap(),
                    None,
                    "{control:?}: a partial address waits for the rest"
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn view_address_rejects_zero_view() {
        for (control, mut message) in every_view_message(CefViewId::FIRST) {
            message[4..VIEW_ADDRESS_END].fill(0);
            assert!(route(&message).is_err(), "{control:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn instance_messages_carry_no_view() {
        let spectrum = crate::audio::spectrum_control(
            &[0.0; 128],
            1,
            Duration::ZERO,
            crate::AudioState::Running,
            false,
        );
        for (control, message) in [
            (InstanceControl::Heartbeat, heartbeat().as_slice()),
            (InstanceControl::Stop, stop().as_slice()),
            (InstanceControl::Spectrum, spectrum.as_slice()),
        ] {
            assert_eq!(
                route(&message[..4]).unwrap(),
                Some(Route::Instance(control)),
                "the signature alone addresses the instance"
            );
        }
        assert_eq!(&heartbeat()[..4], b"WLHB");
        assert_eq!(heartbeat()[8..], [0; INSTANCE_CONTROL_BYTES - 8]);
        assert!(route(b"WLZZ").is_err(), "no other control exists");
    }

    #[test]
    fn status_header_requires_view_only_for_property_and_activity() {
        let status = |kind| Header {
            kind,
            generation: 1,
            sequence: 1,
            nanos: if matches!(kind, Kind::Properties(_)) {
                1
            } else {
                0
            },
            width: 0,
            height: 0,
            payload: 0,
        };
        let second = CefViewId::FIRST.next().unwrap();
        for kind in [Kind::Properties(second), Kind::Activity(second)] {
            let addressed = status(kind);
            assert_eq!(Header::decode(&addressed.encode()).unwrap(), addressed);
            let mut unaddressed = addressed.encode();
            unaddressed[56..60].fill(0);
            assert!(
                Header::decode(&unaddressed).is_err(),
                "{kind:?} needs the view it answers"
            );
        }
        let closed = view_closed_status(second);
        assert_eq!(Header::decode(&closed.encode()).unwrap(), closed);
        for kind in [Kind::ScopeReady, Kind::Heartbeat] {
            let instance = status(kind);
            assert_eq!(Header::decode(&instance.encode()).unwrap(), instance);
            let mut addressed = instance.encode();
            addressed[56..60].copy_from_slice(&1u32.to_le_bytes());
            assert!(
                Header::decode(&addressed).is_err(),
                "{kind:?} belongs to the instance"
            );
        }
        let mut retired = status(Kind::Heartbeat).encode();
        retired[10..12].copy_from_slice(&5u16.to_le_bytes());
        assert!(
            Header::decode(&retired).is_err(),
            "kind 5 is no status of this protocol"
        );
        let mut old = status(Kind::Activity(CefViewId::FIRST)).encode();
        old[7] = 1;
        old[8..10].copy_from_slice(&1u16.to_le_bytes());
        assert!(
            Header::decode(&old).is_err(),
            "no previous protocol version"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn viewport_request_reads_what_the_host_writes_and_rejects_other_versions() {
        let viewport = crate::CefViewport::new([320, 200], 180).unwrap();
        let control = viewport_control(CefViewId::FIRST, viewport, 7);
        assert_eq!(viewport_request(&control).unwrap(), Some((viewport, 7)));
        assert_eq!(
            viewport_request(&control[..VIEWPORT_BYTES - 1]).unwrap(),
            None
        );
        let mut other_version = control;
        other_version[24] = 3;
        assert!(viewport_request(&other_version).is_err());
        let mut trailing = control;
        trailing[32] = 1;
        assert!(viewport_request(&trailing).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn view_lifecycle_controls_round_trip() {
        let second = CefViewId::FIRST.next().unwrap();
        let create = CreateView {
            view: second,
            viewport: crate::CefViewport::new([640, 360], 180).unwrap(),
            generation: (3 << 32) | 7,
            properties: 9,
            startup_deadline: Duration::from_nanos(123_456_789),
        };
        let encoded = create.encode();
        assert_eq!(
            route(&encoded[..4]).unwrap(),
            Some(Route::Instance(InstanceControl::CreateView)),
            "the number is in the body: the signature alone routes it"
        );
        assert_eq!(CreateView::decode(&encoded).unwrap(), Some(create));
        assert_eq!(
            CreateView::decode(&encoded[..CREATE_VIEW_BYTES - 1]).unwrap(),
            None
        );
        let mut trailing = encoded.to_vec();
        trailing.extend_from_slice(&heartbeat());
        assert_eq!(CreateView::decode(&trailing).unwrap(), Some(create));
        for (range, value) in [(4..8, 0u32), (8..12, 0), (16..20, 0), (20..24, 2)] {
            let mut invalid = encoded;
            invalid[range.clone()].copy_from_slice(&value.to_le_bytes());
            assert!(CreateView::decode(&invalid).is_err(), "field {range:?}");
        }
        let mut no_deadline = encoded;
        no_deadline[40..48].fill(0);
        assert!(
            CreateView::decode(&no_deadline).is_err(),
            "a view always has a first-paint deadline"
        );

        let close = close_view(second);
        assert_eq!(
            route(&close[..4]).unwrap(),
            Some(Route::Instance(InstanceControl::CloseView))
        );
        assert_eq!(closed_view(&close).unwrap(), Some(second));
        assert_eq!(closed_view(&close[..CLOSE_VIEW_BYTES - 1]).unwrap(), None);
        for (at, value) in [(4, 0u8), (8, 2), (12, 1)] {
            let mut invalid = close;
            invalid[at..at + 4].fill(0);
            invalid[at] = value;
            assert!(closed_view(&invalid).is_err(), "field at {at}");
        }
    }

    #[test]
    fn view_ids_issue_in_order_and_remember_closed_ids() {
        let first = CefViewId::FIRST;
        let second = first.next().unwrap();
        let third = second.next().unwrap();
        let mut ids = ViewIds::launched();
        assert_eq!(ids.last(), first);
        assert_eq!(ids.state(first), ViewState::Open);
        assert_eq!(ids.state(second), ViewState::Unissued);
        assert!(ids.create(third).is_err(), "a number is never skipped");
        assert!(ids.create(first).is_err(), "a number is never reissued");
        ids.create(second).unwrap();
        assert_eq!((ids.last(), ids.state(second)), (second, ViewState::Open));
        assert!(ids.close(third).is_err(), "an unissued view cannot close");
        ids.close(first).unwrap();
        assert_eq!(ids.state(first), ViewState::Closing);
        assert!(
            ids.close(first).is_err(),
            "a closing view cannot close again"
        );
        assert!(
            ids.released(second).is_err(),
            "only a closing view is released"
        );
        ids.released(first).unwrap();
        assert_eq!(ids.state(first), ViewState::Closed);
        assert!(
            ids.close(first).is_err(),
            "a closed view cannot close again"
        );
        assert!(ids.released(first).is_err(), "a place is released once");
        assert!(
            ids.close(second).is_err(),
            "the last open view closes with the instance"
        );
        assert!(
            ids.create(first).is_err(),
            "a closed number is never reissued"
        );
        ids.create(third).unwrap();
        assert_eq!(ids.state(third), ViewState::Open);
        let mut next = third;
        for _ in 2..MAX_VIEWS {
            next = next.next().unwrap();
            ids.create(next).unwrap();
        }
        let beyond = next.next().unwrap();
        assert!(ids.create(beyond).is_err(), "at most MAX_VIEWS are open");
        assert_eq!(ids.state(beyond), ViewState::Unissued);
        ids.close(next).unwrap();
        assert!(
            ids.create(beyond).is_err(),
            "a closing view keeps its place until its browser is gone"
        );
        ids.released(next).unwrap();
        assert!(
            ids.create(next).is_err(),
            "release frees a place, not the number"
        );
        ids.create(beyond).unwrap();
    }

    #[test]
    fn view_closed_status_names_the_view() {
        let second = CefViewId::FIRST.next().unwrap();
        let status = view_closed_status(second);
        assert_eq!(Header::decode(&status.encode()).unwrap(), status);
        let mut anonymous = status.encode();
        anonymous[56..60].fill(0);
        assert!(
            Header::decode(&anonymous).is_err(),
            "the status names its view"
        );
        for at in [16, 24, 32, 40, 44, 48, 52, 60] {
            let mut invalid = status.encode();
            invalid[at] = 1;
            assert!(Header::decode(&invalid).is_err(), "field at {at}");
        }
    }

    #[test]
    fn renderer_terminated_status_requires_view_and_known_code() {
        let second = CefViewId::FIRST.next().unwrap();
        for code in 0..=7 {
            let termination = RendererTermination::from_code(code).unwrap();
            let status = renderer_terminated_status(second, termination);
            assert_eq!(status.kind.code(), 11);
            assert_eq!(status.nanos, code);
            assert_eq!(Header::decode(&status.encode()).unwrap(), status);
        }
        let status = renderer_terminated_status(second, RendererTermination::Killed);
        let mut anonymous = status.encode();
        anonymous[56..60].fill(0);
        assert!(
            Header::decode(&anonymous).is_err(),
            "the status names its view"
        );
        assert_eq!(
            RendererTermination::from_cef(5),
            Some(RendererTermination::IntegrityFailure)
        );
        assert_eq!(RendererTermination::from_cef(6), None);
        for code in [8u64, 9, u64::from(u32::MAX), u64::MAX] {
            let mut unknown = status.encode();
            unknown[32..40].copy_from_slice(&code.to_le_bytes());
            assert!(
                Header::decode(&unknown).is_err(),
                "there is no termination {code}"
            );
        }
        for at in [16, 24, 40, 44, 48, 52, 60] {
            let mut invalid = status.encode();
            invalid[at] = 1;
            assert!(Header::decode(&invalid).is_err(), "field at {at}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gpu_launched_status_carries_its_number() {
        let status = gpu_launched_status(3);
        assert_eq!(Header::decode(&status.encode()).unwrap(), status);
        assert!(Header::decode(&gpu_launched_status(0).encode()).is_err());
        let mut addressed = status.encode();
        addressed[56] = 1;
        assert!(Header::decode(&addressed).is_err());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn page_problem_status_carries_its_kind_and_a_bounded_text() {
        for kind in CefPageProblemKind::ALL {
            let text = "ю".repeat(crate::cef_page_problem::MAX_TEXT / 2);
            let place = crate::CefPagePlace::file(&"n".repeat(255));
            let record = page_problem_status(&CefPageProblem::new(kind, &text, place));
            assert_eq!(record.len(), MAX_STATUS_BYTES);
            assert_eq!(status_length(&record[..63]).unwrap(), HEADER_BYTES);
            assert_eq!(status_length(&record[..64]).unwrap(), record.len());
            let header = Header::decode(record.first_chunk().unwrap()).unwrap();
            assert_eq!(header.kind, Kind::PageProblem(kind));
            let problem = CefPageProblem::new(kind, "a", crate::CefPagePlace::file("a.js"));
            for problem in [problem.clone(), problem.without_words()] {
                let record = page_problem_status(&problem);
                let header = Header::decode(record.first_chunk().unwrap()).unwrap();
                let text = std::str::from_utf8(&record[HEADER_BYTES..]).unwrap();
                assert_eq!(page_problem(kind, header, text), problem);
            }
        }
        for length in [0, MAX_PROBLEM_BYTES + 1] {
            let problem = CefPageProblem::new(CefPageProblemKind::Console, "a", None);
            let record = page_problem_status(&problem);
            let mut header = Header::decode(record.first_chunk().unwrap()).unwrap();
            header.payload = length as u32;
            assert!(status_length(&header.encode()).is_err());
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn graphics_lost_status_names_its_view_and_nothing_else() {
        let view = CefViewId::FIRST.next().unwrap();
        let status = graphics_lost_status(view);
        assert_eq!(Header::decode(&status.encode()).unwrap(), status);
        let mut unaddressed = status.encode();
        unaddressed[56..60].fill(0);
        assert!(Header::decode(&unaddressed).is_err());
        let mut loaded = status.encode();
        loaded[32] = 1;
        assert!(Header::decode(&loaded).is_err());
    }
    #[test]
    fn frame_rate_control_roundtrips_and_rejects_malformed() {
        for rate in [1, 60, 180, 240] {
            let control = frame_rate(rate);
            assert_eq!(
                route(&control).unwrap(),
                Some(Route::Instance(InstanceControl::FrameRate))
            );
            assert_eq!(requested_frame_rate(&control).unwrap(), Some(rate));
            assert_eq!(
                requested_frame_rate(&control[..FRAME_RATE_BYTES - 1]).unwrap(),
                None
            );
        }
        for refused in [0, 241, u32::MAX] {
            assert!(requested_frame_rate(&frame_rate(refused)).is_err());
        }
        assert!(requested_frame_rate(&sound_view(CefViewId::FIRST)).is_err());
    }
    #[test]
    fn sound_view_control_and_status_roundtrip_and_reject_malformed() {
        let second = CefViewId::FIRST.next().unwrap();
        let control = sound_view(second);
        assert_eq!(
            route(&control[..4]).unwrap(),
            Some(Route::Instance(InstanceControl::SoundView)),
            "the number is in the body: the signature alone routes it"
        );
        assert_eq!(sounding_view(&control).unwrap(), Some(second));
        assert_eq!(
            sounding_view(&control[..SOUND_VIEW_BYTES - 1]).unwrap(),
            None
        );
        let mut trailing = control.to_vec();
        trailing.extend_from_slice(&heartbeat());
        assert_eq!(sounding_view(&trailing).unwrap(), Some(second));
        let mut no_view = control;
        no_view[4..8].fill(0);
        assert!(sounding_view(&no_view).is_err(), "view 0 is no view");
        assert!(sounding_view(&close_view(second)[..SOUND_VIEW_BYTES]).is_err());

        let status = sound_moved_status(second, 7);
        assert_eq!(status.kind.code(), 12);
        assert_eq!(Header::decode(&status.encode()).unwrap(), status);
        let mut anonymous = status.encode();
        anonymous[56..60].fill(0);
        assert!(
            Header::decode(&anonymous).is_err(),
            "the status names its view"
        );
        let mut no_epoch = status.encode();
        no_epoch[16..24].fill(0);
        assert!(
            Header::decode(&no_epoch).is_err(),
            "a sound move always starts an epoch"
        );
        for at in [24, 32, 40, 44, 48, 52, 60] {
            let mut invalid = status.encode();
            invalid[at] = 1;
            assert!(Header::decode(&invalid).is_err(), "field at {at}");
        }
    }

    #[test]
    fn stop_control_is_its_own_message() {
        let stop = stop();
        assert_eq!(&stop[..4], b"WLST");
        assert_eq!(stop[4..8], 1u32.to_le_bytes());
        assert_eq!(stop[8..], [0; INSTANCE_CONTROL_BYTES - 8]);
        assert_ne!(stop, heartbeat());
        assert_eq!(
            route(&stop).unwrap(),
            Some(Route::Instance(InstanceControl::Stop))
        );
    }
}
