//! Exact matching and storage for the scene pool's embedded mip-zero jobs.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use image::ImageDecoder;

use super::{
    Checkpoint, decode_embedded, decompress_mip, embedded_reader, read_header, read_mip,
    read_mip_count,
};
use crate::assets::{Assets, Reader};
use crate::decoded_images::{self, DecodedImages};
use crate::load_trace::{self, Phase};
use crate::{ContentError, DecodedImage, Limits};

const PREFETCH_BYTES: usize = 128 << 20;
const POLL_INTERVAL: Duration = Duration::from_millis(5);

thread_local! {
    static ACTIVE_MEMO: RefCell<Option<Arc<TextureMemo>>> = const { RefCell::new(None) };
    static FIXTURE_HITS: Cell<Option<usize>> = const { Cell::new(None) };
    #[cfg(test)]
    static AFTER_WAIT_CHECKPOINT: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

pub(crate) fn with_loader_memo<T>(memo: Option<&Arc<TextureMemo>>, load: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<TextureMemo>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ACTIVE_MEMO.set(self.0.take());
        }
    }
    let _restore = Restore(ACTIVE_MEMO.replace(memo.cloned()));
    load()
}

/// Counts mip-zero prefetch hits during a fixture load on the current thread.
#[doc(hidden)]
pub fn with_scene_texture_prefetch_hits<T>(load: impl FnOnce() -> T) -> (T, usize) {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FIXTURE_HITS.set(self.0);
        }
    }
    let _restore = Restore(FIXTURE_HITS.replace(Some(0)));
    (load(), FIXTURE_HITS.get().unwrap_or_default())
}

pub(super) fn take(
    bytes: &[u8],
    kind: u32,
    limits: Limits,
    checkpoint: Option<Checkpoint<'_>>,
) -> Result<Option<DecodedImage>, ContentError> {
    let memo = ACTIVE_MEMO.with_borrow(Clone::clone);
    match memo {
        Some(memo) => memo.take(bytes, kind, limits, checkpoint),
        None => Ok(None),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    len: usize,
    kind: u32,
    side: u32,
    decoded_bytes: usize,
}

impl Key {
    fn new(len: usize, kind: u32, limits: Limits) -> Self {
        Self {
            len,
            kind,
            side: limits.texture_side,
            decoded_bytes: limits.decoded_bytes,
        }
    }
}

struct JpegHeader<'src> {
    extent: [u16; 2],
    components: &'src [[u8; 3]],
    first_scan_components: usize,
    metadata: JpegMetadata,
}

#[derive(Default)]
struct JpegMetadata {
    copies: usize,
    reader_scratch: usize,
}

impl JpegMetadata {
    fn peek(&mut self, len: usize) {
        // zune-core 0.5.3 resizes a reusable Vec<u8> in ZReader::peek_at.
        // Vec starts at eight bytes for u8 and doubles on amortized growth.
        if len > self.reader_scratch {
            self.reader_scratch = len.max(8).max(2 * self.reader_scratch);
        }
    }

    fn matches(&mut self, segment: &[u8], prefix: &[u8], min_len: usize) -> bool {
        if segment.len() <= min_len {
            return false;
        }
        self.peek(prefix.len());
        segment.starts_with(prefix)
    }

    fn read(&mut self, marker: u8, segment: &[u8]) -> Option<()> {
        const EXIF: &[u8] = b"Exif\0\0";
        const XMP: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";
        const EXTENDED_XMP: &[u8] = b"http://ns.adobe.com/xmp/extension/\0";
        const ICC: &[u8] = b"ICC_PROFILE\0";
        const GAIN_MAP: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0";
        const MPF: &[u8] = b"MPF\0";
        const IPTC: &[u8] = b"Photoshop 3.0\0";

        // zune-jpeg 0.5.15 copies these payloads (src/headers.rs).
        let len = match marker {
            0xe1 if self.matches(segment, EXIF, EXIF.len()) => segment.len() - EXIF.len(),
            0xe1 if self.matches(segment, XMP, XMP.len()) => segment.len() - XMP.len(),
            0xe1 if self.matches(segment, EXTENDED_XMP, EXTENDED_XMP.len()) => {
                let guid = 32;
                let header = guid + 8; // GUID, total length and offset.
                let data = segment.len().checked_sub(EXTENDED_XMP.len() + header)?;
                self.peek(header);
                self.peek(data);
                // Reassembly can briefly hold the chunks and their combined copy.
                self.copies += 2 * (guid + data);
                return Some(());
            }
            0xe2 if self.matches(segment, ICC, ICC.len() + 2) => segment.len() - ICC.len() - 2,
            0xe2 if self.matches(segment, GAIN_MAP, GAIN_MAP.len()) => {
                let len = segment.len() - GAIN_MAP.len();
                if len > 4 { len } else { 0 }
            }
            0xe2 if self.matches(segment, MPF, MPF.len()) => segment.len() - MPF.len(),
            0xed if self.matches(segment, IPTC, IPTC.len()) => segment.len() - IPTC.len(),
            0xee => {
                self.peek(5); // Adobe signature probe.
                0
            }
            _ => 0,
        };
        self.peek(len);
        self.copies += len;
        Some(())
    }

    fn bytes(&self) -> usize {
        self.copies + self.reader_scratch
    }
}

impl<'src> JpegHeader<'src> {
    fn read(bytes: &'src [u8], extent: [u32; 2]) -> Option<Self> {
        // Bound header parsing, including APP markers zune can read between scans.
        const MAX_HEADER_BYTES: usize = 1 << 20;
        const MAX_MARKERS: usize = 256;
        const SOF0: u8 = 0xc0;
        const SOF1: u8 = 0xc1;
        const SOF2: u8 = 0xc2;
        const SOS: u8 = 0xda;
        const EOI: u8 = 0xd9;
        let mut bytes = bytes.strip_prefix(b"\xff\xd8")?;
        let mut frame = None;
        let mut first_scan_components = None;
        let mut metadata = JpegMetadata::default();
        let mut header_bytes = 0;
        let mut markers = 0;
        loop {
            if first_scan_components.is_some() {
                let start = bytes.iter().position(|&byte| byte == 0xff)?;
                bytes = &bytes[start..];
            }
            bytes = bytes.strip_prefix(b"\xff")?;
            let code = bytes.iter().position(|&byte| byte != 0xff)?;
            let (&marker, tail) = bytes[code..].split_first()?;
            match marker {
                0 | 0xd0..=0xd7 if first_scan_components.is_some() => {
                    // Stuffed entropy byte or restart marker.
                    bytes = tail;
                    continue;
                }
                EOI => {
                    let (extent, components) = frame?;
                    return Some(Self {
                        extent,
                        components,
                        first_scan_components: first_scan_components?,
                        metadata,
                    });
                }
                _ => {}
            }
            let length = usize::from(u16::from_be_bytes(tail.get(..2)?.try_into().ok()?));
            let segment = tail.get(2..length)?;
            bytes = &tail[length..];
            header_bytes += code + 2 + length;
            markers += 1;
            if header_bytes > MAX_HEADER_BYTES || markers > MAX_MARKERS {
                return None;
            }
            match marker {
                SOF0 | SOF1 if frame.is_none() => {
                    let [8, hh, hl, wh, wl, count, components @ ..] = segment else {
                        return None;
                    };
                    let dimensions = [
                        u16::from_be_bytes([*wh, *wl]),
                        u16::from_be_bytes([*hh, *hl]),
                    ];
                    let (components, remainder) = components.as_chunks::<3>();
                    if dimensions.map(u32::from) != extent
                        || !(1..=4).contains(count)
                        || components.len() != usize::from(*count)
                        || !remainder.is_empty()
                        || !matches!(
                            components,
                            [[_, _, _]]
                                | [[_, 0x11 | 0x21 | 0x22, _], [_, 0x11, _], [_, 0x11, _]]
                                | [[_, 0x11, _], [_, 0x11, _], [_, 0x11, _], [_, 0x11, _]]
                        )
                    {
                        return None;
                    }
                    frame = Some((dimensions, components));
                }
                // Progressive JPEGs stay on the ordered loader because their peak depends
                // on full-frame coefficient storage and the decoder's scan processing.
                SOF2 => return None,
                SOS => {
                    let (_, components) = frame?;
                    let count = usize::from(*segment.first()?);
                    if !(1..=components.len()).contains(&count) || segment.len() != 4 + 2 * count {
                        return None;
                    }
                    first_scan_components.get_or_insert(count);
                }
                // zune-jpeg 0.5.15 src/decoder.rs:571-589 reads five APP0 body
                // bytes at this length. Reject the marker to keep both scans aligned.
                0xe0 if length == 6 => return None,
                // A late Adobe marker can change the decoder's input color space.
                0xee if first_scan_components.is_some() => return None,
                0xe0..=0xef => metadata.read(marker, segment)?,
                0xc4 | 0xdb | 0xdd | 0xfe => {}
                _ => return None,
            }
        }
    }

    fn scratch_bytes(&self, color: image::ColorType) -> Option<usize> {
        let [width, height] = self.extent.map(usize::from);
        let mut sampling = [(0, 0, 0); 4];
        let (mut h_max, mut v_max) = (1usize, 1usize);
        for (&[_, factors, _], sample) in self.components.iter().zip(&mut sampling) {
            let h = usize::from(factors >> 4);
            let v = usize::from(factors & 0xf);
            if !matches!(h, 1 | 2 | 4) || !(1..=4).contains(&v) {
                return None;
            }
            // zune-jpeg 0.5.15 src/misc.rs:213-249 uses the running horizontal
            // maximum when calculating each component's stride.
            h_max = h_max.max(h);
            v_max = v_max.max(v);
            let stride = width.div_ceil(8 * h_max) * 8 * h;
            *sample = (h, v, stride);
        }
        let sampled = h_max > 1 || v_max > 1;
        let grayscale = match (self.components.len(), color) {
            (1, image::ColorType::L8) => true,
            (3 | 4, image::ColorType::Rgb8) => false,
            _ => return None,
        };
        let sampling = &sampling[..self.components.len()];
        let (_, _, first_stride) = sampling[0];
        let mut samples = 0usize;
        let mut max_stride = 0usize;
        let mut blocks_per_mcu = 0usize;
        for &(h, v, stride) in sampling {
            // The MCU row holds stride * V * 8 i16s per needed component
            // (zune-jpeg 0.5.15 src/mcu.rs:129-165). Sampled grayscale resets
            // its row dimensions after allocating its upsampler buffers.
            samples += if grayscale {
                width.div_ceil(8) * 8 * 8
            } else {
                stride * v * 8
            };
            if sampled {
                // Two source rows, a resampled first row, and the destination
                // rows (src/components.rs:190-196, src/misc.rs:268-286).
                let ratio = (h_max / h) * (v_max / v);
                samples += stride * (2 * v + v * ratio + ratio * 8);
                max_stride = max_stride.max(stride);
            }
            blocks_per_mcu += h * v;
        }
        if sampled && !grayscale {
            samples += max_stride * 8; // Shared upsampler scratch (src/mcu.rs:189-191).
        }
        if self.first_scan_components != sampling.len() {
            // A baseline first scan missing components also holds every coefficient
            // (64 i16s per padded block) and a second upsampler scratch row during
            // final postprocessing (src/mcu.rs:170-184, 293-295, 330-338).
            let mcus = width.div_ceil(8 * h_max) * height.div_ceil(8 * v_max);
            let coefficients = mcus.checked_mul(blocks_per_mcu * 64)?;
            samples = samples.checked_add(coefficients)?;
            if sampled {
                samples = samples.checked_add(first_stride)?;
            }
        }
        samples.checked_mul(size_of::<i16>())
    }
}

struct MipZero {
    bytes: Arc<Vec<u8>>,
    kind: u32,
    extent: [u32; 2],
    decode_peak: usize,
    limits: Limits,
    /// The store of the loading thread, for the helper that decodes.
    images: Option<Arc<dyn DecodedImages>>,
    #[cfg(test)]
    before_decode: Option<Box<dyn Fn() + Send + Sync>>,
}

impl MipZero {
    fn read(
        data: &[u8],
        asset: &str,
        mut limits: Limits,
        remaining: usize,
    ) -> Result<Option<Self>, ContentError> {
        limits.decoded_bytes = limits.decoded_bytes.min(limits.scene_decoded_bytes);
        let mut reader = Reader::new(data, asset);
        let header = read_header(&mut reader, asset, limits)?;
        if header.is_gif() || !matches!(header.embedded, 2 | 13) {
            return Ok(None);
        }
        read_mip_count(&mut reader, asset)?;
        let mip = read_mip(&mut reader, header.version, asset, limits)?;
        let payload_len = if mip.compression == 1 {
            mip.declared_len
        } else {
            mip.payload.len()
        };
        let kind = header.embedded;
        // JPEG header inspection also retains a copy of the encoded input.
        let inspection_bytes = if kind == 2 {
            payload_len.saturating_mul(2)
        } else {
            payload_len
        };
        if inspection_bytes > remaining {
            return Ok(None);
        }
        let bytes = decompress_mip(mip.payload, mip.compression, mip.declared_len, asset)?;
        let jpeg = match kind {
            2 => match JpegHeader::read(&bytes, mip.extent) {
                Some(header) => Some(header),
                None => return Ok(None),
            },
            // IHDR's interlace method follows its bit depth, color, compression and filter.
            13 if bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
                && bytes.get(28) == Some(&0) =>
            {
                None
            }
            _ => return Ok(None),
        };
        if let Some(jpeg) = &jpeg
            && bytes
                .capacity()
                .saturating_add(bytes.len())
                .saturating_add(jpeg.metadata.bytes())
                > remaining
        {
            return Ok(None);
        }
        let decode_peak = {
            let Ok(decoder) = embedded_reader(&bytes, kind, limits).into_decoder() else {
                return Ok(None);
            };
            let [width, height] = mip.extent;
            if decoder.dimensions() != (width, height) {
                return Ok(None);
            }
            // The decoder reports the expanded PNG bit depth and channels, including tRNS.
            let Ok(native) = usize::try_from(decoder.total_bytes()) else {
                return Ok(None);
            };
            if native > limits.decoded_bytes {
                return Ok(None);
            }
            let color = decoder.color_type();
            let conversion = if color == image::ColorType::Rgba8 {
                0
            } else {
                mip.decoded_len
            };
            // The plan charges the original input separately for both formats.
            // JPEG adds native + max(RGBA8 conversion, input copy + zune scratch
            // + metadata copies and reader scratch). Those buffers drop before
            // conversion (image 0.25.10 src/codecs/jpeg/decoder.rs:30-40, 148-165).
            // PNG adds native + conversion.
            let extra = if let Some(jpeg) = jpeg {
                let Some(scratch_and_copy) = jpeg
                    .scratch_bytes(color)
                    .and_then(|scratch| scratch.checked_add(bytes.len()))
                    .and_then(|bytes| bytes.checked_add(jpeg.metadata.bytes()))
                else {
                    return Ok(None);
                };
                conversion.max(scratch_and_copy)
            } else {
                conversion
            };
            let Some(peak) = native.checked_add(extra) else {
                return Ok(None);
            };
            peak
        };
        Ok(Some(Self {
            bytes: Arc::new(bytes),
            kind,
            extent: mip.extent,
            decode_peak,
            limits,
            images: decoded_images::active(),
            #[cfg(test)]
            before_decode: None,
        }))
    }

    fn run(&self) -> Option<DecodedImage> {
        let _trace = load_trace::span(Phase::TexturePrefetch);
        // A decoder unwind still completes the job so the loader can retry in order.
        catch_unwind(AssertUnwindSafe(|| {
            #[cfg(test)]
            if let Some(before_decode) = &self.before_decode {
                before_decode();
            }
            decode_embedded(
                &self.bytes,
                self.kind,
                self.extent,
                "TEX mip zero",
                self.limits,
                self.images.as_deref(),
            )
            .ok()
        }))
        .ok()
        .flatten()
    }
}

struct DecodeUsage {
    jobs: usize,
    bytes: usize,
}

struct DecodeBudget {
    cap: usize,
    usage: Mutex<DecodeUsage>,
}

impl DecodeBudget {
    const fn new(cap: usize) -> Self {
        Self {
            cap,
            usage: Mutex::new(DecodeUsage { jobs: 0, bytes: 0 }),
        }
    }

    fn reserve(&'static self, bytes: usize, pool_size: usize) -> Option<DecodeReservation> {
        let mut usage = self.usage.lock().expect("texture decode budget poisoned");
        if usage.jobs >= pool_size || bytes > self.cap - usage.bytes {
            return None;
        }
        usage.jobs += 1;
        usage.bytes += bytes;
        Some(DecodeReservation {
            budget: self,
            bytes,
            decoding: true,
        })
    }
}

static DECODE_BUDGET: DecodeBudget = DecodeBudget::new(PREFETCH_BYTES);

struct DecodeReservation {
    budget: &'static DecodeBudget,
    bytes: usize,
    decoding: bool,
}

impl DecodeReservation {
    fn finish_decode(&mut self, rgba_bytes: usize) -> bool {
        let mut usage = self
            .budget
            .usage
            .lock()
            .expect("texture decode budget poisoned");
        let other_bytes = usage.bytes - self.bytes;
        if rgba_bytes > self.budget.cap - other_bytes {
            return false;
        }
        // Release the slot and scratch charge while keeping the pixels covered.
        usage.jobs -= 1;
        usage.bytes = other_bytes + rgba_bytes;
        self.bytes = rgba_bytes;
        self.decoding = false;
        true
    }
}

impl Drop for DecodeReservation {
    fn drop(&mut self) {
        let mut usage = self
            .budget
            .usage
            .lock()
            .expect("texture decode budget poisoned");
        usage.jobs -= usize::from(self.decoding);
        usage.bytes -= self.bytes;
    }
}

pub(crate) struct DecodeJob {
    mip: Arc<MipZero>,
    reservation: DecodeReservation,
}

impl DecodeJob {
    fn decode(self, deadline: Instant, cancel: &dyn Fn() -> bool) -> State {
        let stopped = || cancel() || Instant::now() >= deadline;
        if stopped() {
            return State::Abandoned;
        }
        let (send, receive) = mpsc::channel();
        let Self { mip, reservation } = self;
        let Ok(helper) = thread::Builder::new()
            .name("scene-texture-decode".into())
            .spawn(move || {
                let mut reservation = reservation;
                let image = mip.run();
                drop(mip);
                let ready = match image {
                    Some(image) if reservation.finish_decode(image.rgba.capacity()) => {
                        Some(ReadyMip { image, reservation })
                    }
                    _ => None,
                };
                let _ = send.send(ready);
            })
        else {
            return State::DoneFailed;
        };
        while !stopped() {
            let wait = POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now()));
            match receive.recv_timeout(wait) {
                Ok(ready) => {
                    let _ = helper.join();
                    return ready.map_or(State::DoneFailed, State::DoneOk);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return State::DoneFailed,
            }
        }
        // Dropping the receiver and join handle lets the helper finish independently.
        State::Abandoned
    }
}

enum State {
    Queued,
    Running,
    DoneOk(ReadyMip),
    DoneFailed,
    Abandoned,
}

struct ReadyMip {
    image: DecodedImage,
    reservation: DecodeReservation,
}

struct Entry {
    mip: Arc<MipZero>,
    state: State,
}

pub(crate) struct TexturePlan {
    keys: HashMap<Key, Vec<usize>>,
    entries: Vec<Option<Entry>>,
    // Encoded payload capacities, running decode peaks, and ready RGBA capacities.
    charged: usize,
    cap: usize,
    decode_budget: &'static DecodeBudget,
}

impl Default for TexturePlan {
    fn default() -> Self {
        Self::new(PREFETCH_BYTES)
    }
}

impl TexturePlan {
    fn new(cap: usize) -> Self {
        Self {
            keys: HashMap::new(),
            entries: Vec::new(),
            charged: 0,
            cap,
            decode_budget: &DECODE_BUDGET,
        }
    }

    pub(crate) fn push_asset(&mut self, assets: &Assets, path: &str) -> Option<usize> {
        let remaining = self.cap - self.charged;
        let (data, _) = assets.read_with_origin_bounded(path, remaining).ok()?;
        let mip = MipZero::read(
            &data,
            path,
            assets.limits,
            remaining.saturating_sub(data.capacity()),
        )
        .ok()??;
        drop(data);
        self.push(mip)
    }

    fn push(&mut self, mip: MipZero) -> Option<usize> {
        self.admit(Arc::new(mip))
    }

    fn admit(&mut self, mip: Arc<MipZero>) -> Option<usize> {
        let remaining = self.cap - self.charged;
        if mip.bytes.capacity().saturating_add(mip.decode_peak) > remaining {
            return None;
        }
        let key = Key::new(mip.bytes.len(), mip.kind, mip.limits);
        let index = self.entries.len();
        self.keys.entry(key).or_default().push(index);
        self.charged += mip.bytes.capacity();
        self.entries.push(Some(Entry {
            mip,
            state: State::Queued,
        }));
        Some(index)
    }

    /// The live entry holding exactly these payload bytes.
    fn find(&self, mip: &MipZero) -> Option<usize> {
        let key = Key::new(mip.bytes.len(), mip.kind, mip.limits);
        self.keys.get(&key)?.iter().copied().find(|&index| {
            self.entries[index]
                .as_ref()
                .is_some_and(|entry| entry.mip.bytes == mip.bytes)
        })
    }

    /// Drops a queued entry and its charge; later lookups miss it.
    fn forget(&mut self, index: usize) {
        let Some(entry) = self.entries[index].take() else {
            return;
        };
        self.charged -= entry.mip.bytes.capacity();
        let key = Key::new(entry.mip.bytes.len(), entry.mip.kind, entry.mip.limits);
        if let Some(indices) = self.keys.get_mut(&key) {
            indices.retain(|&known| known != index);
        }
    }
}

pub(crate) struct TextureMemo {
    plan: Mutex<TexturePlan>,
    completed: Condvar,
}

impl TextureMemo {
    pub(crate) fn new(plan: TexturePlan) -> Self {
        Self {
            plan: Mutex::new(plan),
            completed: Condvar::new(),
        }
    }

    /// Merges a later plan of the same load: payloads already held keep their
    /// entry, new ones are admitted within the cap, and queued entries the
    /// plan no longer names are dropped. Returns, by index of `plan`, the
    /// entry each newly admitted job runs.
    pub(crate) fn extend(&self, plan: TexturePlan) -> Vec<Option<usize>> {
        let mut memo = self.plan.lock().expect("texture prefetch memo poisoned");
        let guessed = memo.entries.len();
        let mut wanted = vec![false; guessed];
        let admitted = plan
            .entries
            .into_iter()
            .map(|entry| {
                let mip = entry?.mip;
                if let Some(known) = memo.find(&mip) {
                    if let Some(wanted) = wanted.get_mut(known) {
                        *wanted = true;
                    }
                    return None;
                }
                memo.admit(mip)
            })
            .collect();
        for (index, wanted) in wanted.into_iter().enumerate() {
            let queued = memo.entries[index]
                .as_ref()
                .is_some_and(|entry| matches!(entry.state, State::Queued));
            if !wanted && queued {
                memo.forget(index);
            }
        }
        admitted
    }

    pub(crate) fn start(&self, index: usize, pool_size: usize) -> Option<DecodeJob> {
        let mut plan = self.plan.lock().expect("texture prefetch memo poisoned");
        let remaining = plan.cap - plan.charged;
        let decode_budget = plan.decode_budget;
        let entry = plan.entries[index].as_mut()?;
        let peak = entry.mip.decode_peak;
        if !matches!(entry.state, State::Queued) || peak > remaining {
            return None;
        }
        let reservation =
            decode_budget.reserve(entry.mip.bytes.capacity().saturating_add(peak), pool_size)?;
        entry.state = State::Running;
        let mip = Arc::clone(&entry.mip);
        plan.charged += peak;
        Some(DecodeJob { mip, reservation })
    }

    pub(crate) fn run(
        &self,
        index: usize,
        job: DecodeJob,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) {
        self.complete(index, job.decode(deadline, cancel));
    }

    fn complete(&self, index: usize, state: State) {
        let mut plan = self.plan.lock().expect("texture prefetch memo poisoned");
        let peak = plan.entries[index]
            .as_ref()
            .expect("the loader waits for running texture jobs")
            .mip
            .decode_peak;
        plan.charged -= peak;
        let state = match state {
            State::DoneOk(ready) => {
                let bytes = ready.image.rgba.capacity();
                if bytes <= plan.cap - plan.charged {
                    plan.charged += bytes;
                    State::DoneOk(ready)
                } else {
                    State::DoneFailed
                }
            }
            other => other,
        };
        plan.entries[index]
            .as_mut()
            .expect("the texture entry remains locked")
            .state = state;
        self.completed.notify_all();
    }

    fn take(
        &self,
        bytes: &[u8],
        kind: u32,
        limits: Limits,
        checkpoint: Option<Checkpoint<'_>>,
    ) -> Result<Option<DecodedImage>, ContentError> {
        let mut plan = self.plan.lock().expect("texture prefetch memo poisoned");
        let key = Key::new(bytes.len(), kind, limits);
        let Some(index) = plan.keys.get(&key).and_then(|indices| {
            indices.iter().copied().find(|&index| {
                plan.entries[index]
                    .as_ref()
                    .is_some_and(|entry| entry.mip.bytes.as_slice() == bytes)
            })
        }) else {
            load_trace::count(Phase::TexturePrefetchMiss);
            return Ok(None);
        };
        let running = |plan: &TexturePlan| matches!(&plan.entries[index], Some(entry) if matches!(entry.state, State::Running));
        if checkpoint.is_none()
            && matches!(&plan.entries[index], Some(entry) if matches!(entry.state, State::Running | State::Abandoned))
        {
            // Callers without a checkpoint can use ready pixels without waiting.
            return Ok(None);
        }
        if running(&plan)
            && let Some(checkpoint) = checkpoint
        {
            let _trace = load_trace::span(Phase::TexturePrefetchWait);
            loop {
                drop(plan);
                checkpoint()?;
                #[cfg(test)]
                if let Some(after_checkpoint) = AFTER_WAIT_CHECKPOINT.take() {
                    after_checkpoint();
                }
                plan = self.plan.lock().expect("texture prefetch memo poisoned");
                if !running(&plan) {
                    break;
                }
                (plan, _) = self
                    .completed
                    .wait_timeout_while(plan, POLL_INTERVAL, |plan| running(plan))
                    .expect("texture prefetch memo poisoned while waiting for mip zero");
            }
        }
        let Some(entry) = plan.entries[index].take() else {
            return Ok(None);
        };
        plan.charged -= entry.mip.bytes.capacity();
        if matches!(entry.state, State::Abandoned)
            && let Some(checkpoint) = checkpoint
        {
            // The worker can abandon the decode after the wait checkpoint passed.
            drop(entry);
            drop(plan);
            checkpoint()?;
            return Ok(None);
        }
        if let State::DoneOk(ReadyMip { image, reservation }) = entry.state {
            plan.charged -= image.rgba.capacity();
            drop(reservation);
            load_trace::count(Phase::TexturePrefetchHit);
            if let Some(hits) = FIXTURE_HITS.get() {
                FIXTURE_HITS.set(Some(hits + 1));
            }
            return Ok(Some(image));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    fn png_tex(image: image::DynamicImage) -> Vec<u8> {
        let extent = [image.width(), image.height()];
        let mut png = Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png).unwrap();
        embedded_tex(png.get_ref(), extent, 13)
    }

    fn embedded_tex(payload: &[u8], [width, height]: [u32; 2], kind: u32) -> Vec<u8> {
        let len = u32::try_from(payload.len()).unwrap();

        let mut tex = b"TEXV0005\0TEXI0001\0".to_vec();
        for word in [0u32, 0, width, height, width, height, 0] {
            tex.extend_from_slice(&word.to_le_bytes());
        }
        tex.extend_from_slice(b"TEXB0003\0");
        for word in [1, kind, 1, width, height, 0, len, len] {
            tex.extend_from_slice(&word.to_le_bytes());
        }
        tex.extend_from_slice(payload);
        tex
    }

    fn gray_jpeg(image: &image::GrayImage) -> Vec<u8> {
        let mut jpeg = Vec::new();
        JpegEncoder::new(&mut jpeg).encode_image(image).unwrap();
        jpeg
    }

    fn push_jpeg_segment(jpeg: &mut Vec<u8>, marker: u8, body: &[u8]) {
        let length = u16::try_from(2 + body.len()).unwrap();
        jpeg.extend_from_slice(&[0xff, marker]);
        jpeg.extend_from_slice(&length.to_be_bytes());
        jpeg.extend_from_slice(body);
    }

    fn jpeg_scan_parts(jpeg: &[u8]) -> (&[u8], &[u8], &[u8]) {
        let sos = jpeg
            .windows(2)
            .position(|bytes| bytes == b"\xff\xda")
            .unwrap();
        let (headers, scan) = jpeg.split_at(sos);
        let length = usize::from(u16::from_be_bytes([scan[2], scan[3]]));
        let (scan_header, entropy) = scan.split_at(2 + length);
        (
            headers,
            scan_header,
            entropy.strip_suffix(b"\xff\xd9").unwrap(),
        )
    }

    #[test]
    fn baseline_jpeg_accounts_for_all_icc_profile_chunks() {
        use image::ImageEncoder;

        const ICC_BYTES: usize = 80 << 10;
        let extent = [17, 9];
        let image = image::GrayImage::new(extent[0], extent[1]);
        let baseline = gray_jpeg(&image);
        let mut profiled = Vec::new();
        let mut encoder = JpegEncoder::new(&mut profiled);
        // The encoder splits the profile data across APP2 segments.
        encoder.set_icc_profile(vec![0x42; ICC_BYTES]).unwrap();
        encoder.encode_image(&image).unwrap();

        let header = JpegHeader::read(&profiled, extent).expect("inspect JPEG with split ICC");
        assert!(header.metadata.copies >= ICC_BYTES);
        assert!(header.metadata.bytes() >= ICC_BYTES);

        let peak = |payload: &[u8]| {
            let tex = embedded_tex(payload, extent, 2);
            MipZero::read(&tex, "profiled.tex", Limits::default(), PREFETCH_BYTES)
                .unwrap()
                .unwrap()
                .decode_peak
        };
        assert!(
            peak(&profiled) >= peak(&baseline) + (profiled.len() - baseline.len()) + ICC_BYTES,
            "the peak includes ICC copies in addition to the larger encoded input"
        );
    }

    #[test]
    fn baseline_jpeg_accounts_for_app1_xmp() {
        let extent = [17, 9];
        let baseline = gray_jpeg(&image::GrayImage::new(extent[0], extent[1]));
        let xmp = br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"/>"#;
        let mut segment = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
        segment.extend_from_slice(xmp);
        let mut payload = b"\xff\xd8".to_vec();
        push_jpeg_segment(&mut payload, 0xe1, &segment);
        payload.extend_from_slice(&baseline[2..]);

        let header = JpegHeader::read(&payload, extent).expect("inspect JPEG with APP1 XMP");
        assert_eq!(header.metadata.copies, xmp.len());
        assert!(header.metadata.reader_scratch >= xmp.len());
    }

    #[test]
    fn baseline_jpeg_with_restart_marker_prefetches_the_same_pixels() {
        static BUDGET: DecodeBudget = DecodeBudget::new(PREFETCH_BYTES);
        const LEFT: u8 = 40;
        const RIGHT: u8 = 190;
        let extent = [16, 8];
        let baseline = gray_jpeg(&image::GrayImage::from_fn(extent[0], extent[1], |x, _| {
            image::Luma([if x < 8 { LEFT } else { RIGHT }])
        }));
        let left = gray_jpeg(&image::GrayImage::from_pixel(8, 8, image::Luma([LEFT])));
        let right = gray_jpeg(&image::GrayImage::from_pixel(8, 8, image::Luma([RIGHT])));
        let (headers, scan_header, _) = jpeg_scan_parts(&baseline);
        let mut payload = headers.to_vec();
        // Each independently encoded 8x8 block starts with a zero DC predictor.
        push_jpeg_segment(&mut payload, 0xdd, &1u16.to_be_bytes()); // DRI: one MCU.
        payload.extend_from_slice(scan_header);
        payload.extend_from_slice(jpeg_scan_parts(&left).2);
        payload.extend_from_slice(b"\xff\xd0"); // RST0.
        payload.extend_from_slice(jpeg_scan_parts(&right).2);
        payload.extend_from_slice(b"\xff\xd9"); // EOI.

        let limits = Limits::default();
        let tex = embedded_tex(&payload, extent, 2);
        let mip = MipZero::read(&tex, "restart.tex", limits, PREFETCH_BYTES)
            .unwrap()
            .expect("restart markers are supported by prefetch");
        let mut plan = TexturePlan {
            decode_budget: &BUDGET,
            ..TexturePlan::default()
        };
        let index = plan.push(mip).unwrap();
        let memo = TextureMemo::new(plan);
        let job = memo
            .start(index, 1)
            .expect("the restart JPEG fits the budget");
        memo.run(index, job, Instant::now() + Duration::from_secs(2), &|| {
            false
        });
        let prefetched = memo.take(&payload, 2, limits, None).unwrap().unwrap();
        let ordered = decode_embedded(
            &Arc::new(payload.clone()),
            2,
            extent,
            "restart.tex",
            limits,
            None,
        )
        .unwrap();
        assert_eq!(prefetched, ordered);
        assert_eq!(
            ordered,
            decode_embedded(&Arc::new(baseline), 2, extent, "baseline.tex", limits, None).unwrap(),
            "the restart fixture decodes both blocks of the original image"
        );
    }

    #[test]
    fn progressive_jpeg_and_interlaced_png_stay_on_the_ordered_loader() {
        let fixtures: [(u32, &[u8]); 2] = [
            (
                2,
                include_bytes!("../tests/fixtures/prefetch-progressive.jpg"),
            ),
            (
                13,
                include_bytes!("../tests/fixtures/prefetch-interlaced.png"),
            ),
        ];
        let limits = Limits::default();
        for (kind, payload) in fixtures {
            let tex = embedded_tex(payload, [17, 9], kind);
            assert!(
                MipZero::read(&tex, "texture.tex", limits, PREFETCH_BYTES)
                    .unwrap()
                    .is_none()
            );
            let image = crate::texture::decode_texture(&tex, "texture.tex", limits).unwrap();
            assert_eq!([image.width, image.height], [17, 9]);
        }
    }

    #[test]
    fn nonstandard_jpeg_sampling_stays_on_the_ordered_loader() {
        let mut payload = include_bytes!("../tests/fixtures/prefetch-baseline.jpg").to_vec();
        let frame = payload
            .windows(2)
            .position(|bytes| bytes == [0xff, 0xc0])
            .expect("baseline fixture has a SOF0 marker");
        payload[frame + 11] = 0x23;
        payload[frame + 14] = 0x13;
        let limits = Limits::default();
        embedded_reader(&payload, 2, limits)
            .into_decoder()
            .expect("zune accepts the nonstandard frame header");
        let tex = embedded_tex(&payload, [17, 9], 2);
        assert!(
            MipZero::read(&tex, "nonstandard.tex", limits, PREFETCH_BYTES)
                .expect("inspect JPEG texture")
                .is_none()
        );
    }

    #[test]
    fn baseline_jpeg_accounts_for_exif_between_scans() {
        let baseline = include_bytes!("../tests/fixtures/prefetch-baseline-multiscan.jpg");
        let mut scans = baseline
            .windows(2)
            .enumerate()
            .filter(|(_, marker)| *marker == [0xff, 0xda]);
        let (second_scan, _) = scans.nth(1).expect("fixture has multiple scans");
        let mut payload = baseline[..second_scan].to_vec();
        const EXIF_BYTES: usize = 32;
        payload.extend_from_slice(b"\xff\xe1");
        payload.extend_from_slice(
            &u16::try_from(2 + 6 + EXIF_BYTES)
                .expect("EXIF fixture fits one APP1 segment")
                .to_be_bytes(),
        );
        payload.extend_from_slice(b"Exif\0\0");
        payload.extend_from_slice(&[0x42; EXIF_BYTES]);
        payload.extend_from_slice(&baseline[second_scan..]);
        let header = JpegHeader::read(&payload, [17, 9]).expect("inspect multiscan baseline JPEG");
        assert_eq!(header.metadata.copies, EXIF_BYTES);
        assert_eq!(header.metadata.reader_scratch, EXIF_BYTES);
    }

    #[test]
    fn baseline_jpeg_reserves_zune_buffers_for_single_and_multiple_scans() {
        static BUDGET: DecodeBudget = DecodeBudget::new(PREFETCH_BYTES);
        let baseline = include_bytes!("../tests/fixtures/prefetch-baseline.jpg");
        const ICC_BYTES: usize = 32;
        let mut with_icc = b"\xff\xd8\xff\xe2".to_vec();
        with_icc.extend_from_slice(
            &u16::try_from(2 + 14 + ICC_BYTES)
                .expect("ICC fixture fits one APP2 segment")
                .to_be_bytes(),
        );
        with_icc.extend_from_slice(b"ICC_PROFILE\0\x01\x01");
        with_icc.extend_from_slice(&[0x42; ICC_BYTES]);
        with_icc.extend_from_slice(&baseline[2..]);
        let fixtures: [(&[u8], usize, usize, usize); 3] = [
            (baseline, 0, 0, 0),
            (&with_icc, 0, ICC_BYTES, ICC_BYTES),
            (
                include_bytes!("../tests/fixtures/prefetch-baseline-multiscan.jpg"),
                2 * (2 * 6 * 64 + 32),
                0,
                0,
            ),
        ];
        let limits = Limits::default();
        for (payload, extra_scan_scratch, reader_scratch, icc_copy) in fixtures {
            let tex = embedded_tex(payload, [17, 9], 2);
            let mip = MipZero::read(&tex, "baseline.tex", limits, PREFETCH_BYTES)
                .unwrap()
                .unwrap();
            // Two 4:2:0 MCUs per row give strides of 32, 16 and 16. The raw
            // rows, component upsamplers and shared scratch each use i16s.
            let raw = (32 * 2 + 16 + 16) * 8;
            let upsamplers = 32 * (4 + 2 + 8) + 2 * 16 * (2 + 4 + 32);
            let shared = 32 * 8;
            let scratch = 2 * (raw + upsamplers + shared) + extra_scan_scratch;
            let native_rgb = 17 * 9 * 3;
            let rgba8 = 17 * 9 * 4;
            let base_peak = native_rgb + rgba8.max(payload.len() + scratch + reader_scratch);
            let peak = base_peak + icc_copy;
            assert_eq!(mip.decode_peak, peak);

            let reserved = mip.bytes.capacity() + peak;
            let mut plan = TexturePlan::new(reserved);
            plan.decode_budget = &BUDGET;
            let index = plan.push(mip).unwrap();
            let memo = TextureMemo::new(plan);
            let job = memo.start(index, 1).expect("the full peak fits");
            assert_eq!(
                BUDGET
                    .usage
                    .lock()
                    .expect("texture decode budget poisoned")
                    .bytes,
                reserved
            );
            drop(job);
        }
    }

    #[test]
    fn rgba16_png_reserves_the_native_buffer_and_rgba8_conversion() {
        static BUDGET: DecodeBudget = DecodeBudget::new(PREFETCH_BYTES);
        let tex = png_tex(image::DynamicImage::ImageRgba16(
            image::ImageBuffer::from_pixel(16, 8, image::Rgba([1234, 0, 0, 65535])),
        ));
        let read = || {
            MipZero::read(&tex, "rgba16.tex", Limits::default(), tex.len())
                .unwrap()
                .unwrap()
        };
        let mip = read();
        let encoded = mip.bytes.capacity();
        let rgba8 = 16 * 8 * 4;
        let peak = 16 * 8 * 8 + rgba8;
        assert_eq!(mip.decode_peak, peak);
        assert!(TexturePlan::new(encoded + rgba8).push(mip).is_none());

        let mut plan = TexturePlan::new(encoded + peak);
        plan.decode_budget = &BUDGET;
        let index = plan.push(read()).unwrap();
        let memo = TextureMemo::new(plan);
        let job = memo.start(index, 1).expect("the full peak fits");
        assert_eq!(BUDGET.usage.lock().unwrap().bytes, encoded + peak);
        let State::DoneOk(decoded) = job.decode(Instant::now() + Duration::from_secs(2), &|| false)
        else {
            panic!("the admitted PNG must decode");
        };
        assert_eq!(decoded.image.rgba.len(), rgba8);
    }

    #[test]
    fn extension_keeps_exact_payloads_admits_new_ones_and_forgets_dropped_guesses() {
        static BUDGET: DecodeBudget = DecodeBudget::new(PREFETCH_BYTES);
        let limits = Limits::default();
        let mip = |bytes: &[u8]| MipZero {
            bytes: Arc::new(bytes.to_vec()),
            kind: 13,
            extent: [4, 4],
            decode_peak: 64,
            limits,
            images: None,
            before_decode: None,
        };
        let plan = |payloads: &[&[u8]]| {
            let mut plan = TexturePlan::new(PREFETCH_BYTES);
            plan.decode_budget = &BUDGET;
            for payload in payloads {
                plan.push(mip(payload)).unwrap();
            }
            plan
        };
        let kept: &[u8] = b"kept payload";
        let dropped: &[u8] = b"guessed only";
        // Same length, kind and limits as `kept`, different bytes.
        let lookalike: &[u8] = b"kept PAYLOAD";
        assert_eq!(lookalike.len(), kept.len());

        let memo = TextureMemo::new(plan(&[kept, dropped]));
        let charged = |memo: &TextureMemo| memo.plan.lock().unwrap().charged;
        assert_eq!(charged(&memo), kept.len() + dropped.len());
        let admitted = memo.extend(plan(&[kept, lookalike]));
        assert_eq!(
            admitted,
            [None, Some(2)],
            "the held payload adds no job; the lookalike is a new entry"
        );
        let held = memo.plan.lock().unwrap();
        assert!(
            held.entries[0].is_some(),
            "the guessed payload keeps its entry"
        );
        assert!(held.entries[1].is_none(), "the dropped guess is forgotten");
        assert_eq!(held.find(&mip(lookalike)), Some(2));
        assert_eq!(held.find(&mip(dropped)), None);
        drop(held);
        assert_eq!(
            charged(&memo),
            kept.len() + lookalike.len(),
            "the dropped guess returns its charge"
        );
        assert!(memo.start(1, 1).is_none(), "a forgotten entry never starts");
        assert!(memo.start(0, 1).is_some());
    }

    #[test]
    fn reservations_and_unconsumed_results_block_worker_admission() {
        static BUDGET: DecodeBudget = DecodeBudget::new(PREFETCH_BYTES);
        let png = |channel| {
            let image = image::RgbaImage::from_pixel(16, 16, image::Rgba([channel, 0, 0, 255]));
            let mut bytes = std::io::Cursor::new(Vec::new());
            image.write_to(&mut bytes, image::ImageFormat::Png).unwrap();
            bytes.into_inner().into_boxed_slice().into_vec()
        };
        let first_bytes = png(13);
        let second_bytes = png(29);
        let estimate = 16 * 16 * 4;
        let limits = Limits::default();
        let mut plan = TexturePlan::new(estimate + first_bytes.len() + second_bytes.len());
        plan.decode_budget = &BUDGET;
        let mip = |bytes: Vec<u8>| MipZero {
            bytes: Arc::new(bytes),
            kind: 13,
            extent: [16, 16],
            decode_peak: estimate,
            limits,
            images: None,
            before_decode: None,
        };
        let first = plan.push(mip(first_bytes.clone())).unwrap();
        let second = plan.push(mip(second_bytes)).unwrap();
        let memo = TextureMemo::new(plan);

        let started = memo.start(first, 2).expect("first mip fits the pool");
        assert!(
            memo.start(second, 2).is_none(),
            "running mip reserves capacity"
        );
        let state = started.decode(Instant::now() + Duration::from_secs(2), &|| false);
        let State::DoneOk(ready) = &state else {
            panic!("the admitted PNG must decode");
        };
        let ptr = ready.image.rgba.as_ptr();
        memo.complete(first, state);
        assert!(
            memo.start(second, 2).is_none(),
            "unconsumed mip retains its charge"
        );

        let mut other = first_bytes.clone();
        other[0] ^= 1;
        assert!(
            memo.take(&other, 13, limits, None).unwrap().is_none(),
            "compare exact bytes"
        );
        assert!(
            memo.take(&first_bytes, 2, limits, None).unwrap().is_none(),
            "compare format"
        );
        let tight = Limits {
            decoded_bytes: limits.decoded_bytes - 1,
            ..limits
        };
        assert!(
            memo.take(&first_bytes, 13, tight, None).unwrap().is_none(),
            "compare limits"
        );
        let taken = memo
            .take(&first_bytes, 13, limits, None)
            .unwrap()
            .expect("first mip is ready");
        assert_eq!(
            taken.rgba.as_ptr(),
            ptr,
            "move the worker's RGBA allocation"
        );
        assert!(
            memo.take(&first_bytes, 13, limits, None).unwrap().is_none(),
            "consume only once"
        );
        assert!(
            memo.start(second, 2).is_some(),
            "consumption releases capacity"
        );
    }

    #[test]
    fn unread_mips_and_an_abandoned_decode_share_the_decode_budget() {
        use std::sync::OnceLock;

        static BUDGET: OnceLock<DecodeBudget> = OnceLock::new();
        let limits = Limits::default();
        let tex = png_tex(image::DynamicImage::ImageRgba8(image::RgbaImage::new(
            16, 16,
        )));
        let read = || {
            MipZero::read(&tex, "fixture.tex", limits, tex.len())
                .unwrap()
                .unwrap()
        };
        let mut blocked = read();
        let charge = blocked.bytes.capacity() + blocked.decode_peak;
        let rgba_bytes = 16 * 16 * 4;
        // Fits the old decode, one ready mip and one more decode at the same time.
        let cap = 2 * charge + rgba_bytes;
        let budget = BUDGET.get_or_init(|| DecodeBudget::new(cap));
        let (started, start_signal) = mpsc::channel();
        let (release, release_signal) = mpsc::channel();
        let release_signal = Mutex::new(release_signal);
        blocked.before_decode = Some(Box::new(move || {
            started.send(()).unwrap();
            let _ = release_signal.lock().unwrap().recv();
        }));
        let new_plan = || TexturePlan {
            decode_budget: budget,
            ..TexturePlan::default()
        };
        let mut old_scene = new_plan();
        let index = old_scene.push(blocked).unwrap();
        let old_scene = TextureMemo::new(old_scene);
        let job = old_scene.start(index, 2).unwrap();
        let cancelled = AtomicBool::new(false);
        let deadline = || Instant::now() + Duration::from_secs(5);
        thread::scope(|scope| {
            scope.spawn(|| old_scene.run(index, job, deadline(), &|| cancelled.load(Relaxed)));
            start_signal.recv_timeout(Duration::from_secs(2)).unwrap();
            cancelled.store(true, Relaxed);
        });
        assert!(matches!(
            old_scene.plan.lock().unwrap().entries[index]
                .as_ref()
                .unwrap()
                .state,
            State::Abandoned
        ));
        drop(old_scene);

        let mut new_scene = new_plan();
        let first = new_scene.push(read()).unwrap();
        let second = new_scene.push(read()).unwrap();
        let next = new_scene.push(read()).unwrap();
        let new_scene = TextureMemo::new(new_scene);
        for index in [first, second] {
            let job = new_scene
                .start(index, 2)
                .expect("the decode fits the budget");
            new_scene.run(index, job, deadline(), &|| false);
        }
        assert!(
            new_scene.start(next, 2).is_none(),
            "the old decode and both unread mips leave too few bytes for another decode"
        );
        let mip = read();
        let taken = new_scene
            .take(&mip.bytes, mip.kind, limits, None)
            .unwrap()
            .unwrap();
        assert_eq!(taken.rgba.capacity(), rgba_bytes);
        let job = new_scene
            .start(next, 2)
            .expect("take released the ready mip's charge");
        new_scene.run(next, job, deadline(), &|| false);

        drop(new_scene);
        assert!(
            budget.reserve(cap - charge, 2).is_some(),
            "dropping the memo releases both unread mips' charges"
        );
        release.send(()).unwrap();
    }

    #[test]
    fn abandonment_between_checkpoint_and_relock_prevents_synchronous_decode() {
        use crate::invalid;
        use crate::texture::{DecodeError, EMBEDDED_DECODE_CALLS, decode_texture_source};

        static BUDGET: DecodeBudget = DecodeBudget::new(PREFETCH_BYTES);
        let limits = Limits::default();
        let tex = png_tex(image::DynamicImage::ImageRgba8(image::RgbaImage::new(2, 2)));
        let mip = MipZero::read(&tex, "cancelled.tex", limits, tex.len())
            .unwrap()
            .unwrap();
        let mut plan = TexturePlan {
            decode_budget: &BUDGET,
            ..TexturePlan::default()
        };
        let index = plan.push(mip).unwrap();
        let memo = Arc::new(TextureMemo::new(plan));
        let job = memo.start(index, 1).expect("texture admitted to the pool");
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_memo = Arc::clone(&memo);
        let worker_cancelled = Arc::clone(&cancelled);
        AFTER_WAIT_CHECKPOINT.set(Some(Box::new(move || {
            worker_cancelled.store(true, Relaxed);
            worker_memo.run(index, job, Instant::now() + Duration::from_secs(2), &|| {
                worker_cancelled.load(Relaxed)
            });
        })));

        let checkpoint_calls = Cell::new(0);
        let checkpoint = || {
            checkpoint_calls.set(checkpoint_calls.get() + 1);
            if cancelled.load(Relaxed) {
                return Err(invalid("scene.json", "scene preparation cancelled"));
            }
            Ok(())
        };
        let before = EMBEDDED_DECODE_CALLS.get();
        let result = with_loader_memo(Some(&memo), || {
            decode_texture_source(&tex, "cancelled.tex", limits, Some(&checkpoint))
        });
        assert_eq!(EMBEDDED_DECODE_CALLS.get() - before, 0);
        assert_eq!(checkpoint_calls.get(), 2);
        let Err(DecodeError::Interrupted(error)) = result else {
            panic!("the loader must return the checkpoint error");
        };
        assert_eq!(
            error.to_string(),
            "scene.json: invalid content: scene preparation cancelled"
        );
    }

    #[test]
    fn cancelled_load_abandons_a_blocked_decode_but_keeps_its_reservation() {
        use crate::shader::{
            prefetch::{Helpers, Plan, with_scene_shader_prefetch_threads},
            worker::NoCompileHost,
        };
        use crate::{SceneLoadOptions, invalid};

        static BUDGET: DecodeBudget = DecodeBudget::new(PREFETCH_BYTES);
        let limits = Limits::default();
        let tex = png_tex(image::DynamicImage::ImageRgba8(
            image::RgbaImage::from_pixel(2, 2, image::Rgba([13, 0, 0, 255])),
        ));
        let mut mip = MipZero::read(&tex, "blocked.tex", limits, tex.len())
            .unwrap()
            .unwrap();
        let charge = mip.bytes.capacity() + mip.decode_peak;
        let (started, start_signal) = mpsc::channel();
        let (release, release_signal) = mpsc::channel();
        let release_signal = Mutex::new(release_signal);
        mip.before_decode = Some(Box::new(move || {
            started.send(()).unwrap();
            let _ = release_signal.lock().unwrap().recv();
        }));
        let mut textures = TexturePlan {
            decode_budget: &BUDGET,
            ..TexturePlan::default()
        };
        let index = textures.push(mip).unwrap();
        let plan = Plan::with_texture_for_test(textures, index);

        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&cancelled);
        let (waiting, wait_signal) = mpsc::channel();
        let (returned, return_signal) = mpsc::channel();
        let loader = thread::spawn(move || {
            let options = SceneLoadOptions {
                shader_host: &NoCompileHost,
                deadline: Instant::now() + Duration::from_secs(5),
                cancel: &|| cancel.load(Relaxed),
            };
            let helpers = with_scene_shader_prefetch_threads(1, Helpers::for_scene);
            let result = plan.load(Some(&options), helpers, |_| {
                start_signal.recv_timeout(Duration::from_secs(2)).unwrap();
                let announced = Cell::new(false);
                let checkpoint = || {
                    if !announced.replace(true) {
                        waiting.send(()).unwrap();
                    }
                    if (options.cancel)() {
                        return Err(invalid("scene.json", "scene preparation cancelled"));
                    }
                    Ok(())
                };
                super::super::decode_texture_source(&tex, "blocked.tex", limits, Some(&checkpoint))
                    .map_err(|error| error.with_scene_budget_context(0, limits))
            });
            returned.send(result).unwrap();
        });

        wait_signal.recv_timeout(Duration::from_secs(2)).unwrap();
        cancelled.store(true, Relaxed);
        let error = return_signal
            .recv_timeout(Duration::from_millis(100))
            .expect("the load must return while the helper is still blocked")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "scene.json: invalid content: scene preparation cancelled"
        );
        assert_eq!(BUDGET.usage.lock().unwrap().bytes, charge);
        assert!(BUDGET.reserve(PREFETCH_BYTES - charge + 1, 2).is_none());
        assert!(
            BUDGET.reserve(0, 1).is_none(),
            "the blocked helper still owns its slot"
        );

        release.send(()).unwrap();
        loader.join().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while BUDGET.usage.lock().unwrap().bytes != 0 {
            assert!(
                Instant::now() < deadline,
                "the helper must release its reservation"
            );
            thread::sleep(POLL_INTERVAL);
        }
        assert_eq!(BUDGET.usage.lock().unwrap().jobs, 0);
        assert!(BUDGET.reserve(PREFETCH_BYTES, 1).is_some());
    }
}
