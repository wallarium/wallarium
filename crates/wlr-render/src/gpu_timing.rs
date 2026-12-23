//! Opt-in GPU time per render pass (measurement only, decision `render/gpu-pass-timing-opt-in`).
//!
//! `WLR_GPU_PASS_TIMING=<file>` makes [`Gpu::new`](crate::Gpu::new) request
//! `TIMESTAMP_QUERY` (and `TIMESTAMP_QUERY_INSIDE_ENCODERS` when the adapter has
//! it) and every scene renderer then writes begin/end timestamps around its
//! passes. A layout line describes the prepared scene, then cumulative totals
//! per pass label are appended as one JSON line per second. A measurement window
//! is the difference of two totals lines. New detail labels beyond the per-renderer
//! limit are counted under `other`. Queue uploads precede the submitted encoders
//! and are outside their timestamp spans.
//!
//! Without the variable nothing here exists: no feature request, no query set,
//! no branch beyond one `Option` check per encoder.
use std::{
    collections::{BTreeMap, HashSet},
    fmt::Write as _,
    io::Write as _,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use wlr_content::{ImageSource, Scene, SceneDraw};

use crate::{Gpu, PreparedPass, SceneRenderer};

/// Environment variable naming the JSONL output file.
pub const ENV: &str = "WLR_GPU_PASS_TIMING";

/// Timestamp pairs one encoder may record; spans past it are not timed.
const SPANS: u32 = 512;
static SPAN_LIMIT_WARNED: AtomicBool = AtomicBool::new(false);
/// Per-renderer label budget with room for hundreds of passes and size variants.
/// Includes the reserved static labels and the overflow label.
const MAX_LABELS: usize = 1024;
const OVERFLOW_LABEL: &str = "other";
static LABEL_LIMIT_WARNED: AtomicBool = AtomicBool::new(false);
/// Fixed labels from production, composition and bloom, in addition to `NATIVE_LABELS`.
const STATIC_LABELS: &[&str] = &[
    "produce",
    "authored",
    "snapshot_clear",
    "compose",
    "redraw",
    "compose_clear",
    "snapshot_present",
    "margins",
    "bloom_extract",
    "bloom_blur_x",
    "bloom_blur_y",
    "bloom_combine",
    "bloom_present",
];
/// Readbacks in flight; an encoder finding none free is not timed.
const RING: usize = 8;
const FREE: u8 = 0;
/// Resolved into by an encoder; mapped after that encoder is submitted.
const RESOLVED: u8 = 1;
const MAPPING: u8 = 2;
const READY: u8 = 3;
const FLUSH: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct Interner(HashSet<Arc<str>>);

impl Default for Interner {
    fn default() -> Self {
        // Reserve fixed labels before any details can fill the budget.
        Self(
            STATIC_LABELS
                .iter()
                .copied()
                .chain(NATIVE_LABELS)
                .chain([OVERFLOW_LABEL])
                .map(Arc::from)
                .collect(),
        )
    }
}

impl Interner {
    fn intern(&mut self, label: &str) -> Arc<str> {
        if let Some(label) = self.0.get(label) {
            return Arc::clone(label);
        }
        if self.0.len() >= MAX_LABELS {
            if !LABEL_LIMIT_WARNED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "{ENV}: GPU timing label limit of {MAX_LABELS} reached, grouping new labels under {OVERFLOW_LABEL}"
                );
            }
            return Arc::clone(
                self.0
                    .get(OVERFLOW_LABEL)
                    .expect("the overflow label is reserved at initialization"),
            );
        }
        let label = Arc::<str>::from(label);
        self.0.insert(Arc::clone(&label));
        label
    }
}

#[derive(Debug)]
struct SpanLabels {
    detail: Arc<str>,
    aggregate: Option<Arc<str>>,
}

/// Device features to request when timing is enabled and available.
pub(crate) fn requested_features(adapter: &wgpu::Adapter) -> wgpu::Features {
    if std::env::var_os(ENV).is_none() {
        return wgpu::Features::empty();
    }
    adapter.features()
        & (wgpu::Features::TIMESTAMP_QUERY | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS)
}

#[derive(Debug)]
struct Readback {
    buffer: wgpu::Buffer,
    state: Arc<AtomicU8>,
    labels: Vec<SpanLabels>,
}

#[derive(Debug)]
pub(crate) struct Timing {
    set: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    ring: Vec<Readback>,
    /// Labels of the spans recorded into the encoder being built.
    labels: Vec<SpanLabels>,
    interner: Interner,
    inside_encoders: bool,
    period_ns: f64,
    /// Keys come from the interner, so cumulative totals share its label bound.
    totals: BTreeMap<Arc<str>, (u64, u64)>,
    start: Instant,
    flushed: Instant,
    sink: PathBuf,
}

impl Timing {
    /// Finds the output path when timing is requested and supported.
    pub(crate) fn sink(gpu: &Gpu) -> Option<PathBuf> {
        let sink = PathBuf::from(std::env::var_os(ENV)?);
        if !gpu
            .device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY)
        {
            eprintln!("{ENV}: adapter has no TIMESTAMP_QUERY; pass timing disabled");
            return None;
        }
        Some(sink)
    }

    pub(crate) fn new(gpu: &Gpu, sink: PathBuf) -> Box<Self> {
        let bytes = u64::from(SPANS) * 2 * 8;
        let set = gpu.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("pass-timing"),
            ty: wgpu::QueryType::Timestamp,
            count: SPANS * 2,
        });
        let resolve = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("pass-timing-resolve"),
            size: bytes,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let ring = (0..RING)
            .map(|_| Readback {
                buffer: gpu.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("pass-timing-readback"),
                    size: bytes,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                }),
                state: Arc::new(AtomicU8::new(FREE)),
                labels: Vec::new(),
            })
            .collect();
        let now = Instant::now();
        Box::new(Self {
            set,
            resolve,
            ring,
            labels: Vec::with_capacity(SPANS as usize),
            interner: Interner::default(),
            inside_encoders: gpu
                .device
                .features()
                .contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS),
            period_ns: f64::from(gpu.queue.timestamp_period()),
            totals: BTreeMap::new(),
            start: now,
            flushed: now,
            sink,
        })
    }

    /// Starts the spans of a new encoder, dropping any of an encoder that
    /// failed before it resolved them.
    pub(crate) fn begin(&mut self) {
        self.labels.clear();
    }

    fn next(&mut self, label: &str, aggregate: Option<&'static str>) -> Option<u32> {
        let index = self.labels.len() as u32;
        if index >= SPANS {
            if !SPAN_LIMIT_WARNED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "{ENV}: more than {SPANS} GPU spans in an encoder; measurements truncated"
                );
            }
            return None;
        }
        self.labels.push(SpanLabels {
            detail: self.interner.intern(label),
            aggregate: aggregate.map(|label| self.interner.intern(label)),
        });
        Some(index * 2)
    }

    /// Timestamp writes for one render pass labelled `label`.
    pub(crate) fn pass(&mut self, label: &str) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        self.pass_with_aggregate(label, None)
    }

    /// Attribute one pass measurement to its detailed label and, if given,
    /// the existing aggregate label.
    pub(crate) fn pass_with_aggregate(
        &mut self,
        label: &str,
        aggregate: Option<&'static str>,
    ) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        let first = self.next(label, aggregate)?;
        Some(wgpu::RenderPassTimestampWrites {
            query_set: &self.set,
            beginning_of_pass_write_index: Some(first),
            end_of_pass_write_index: Some(first + 1),
        })
    }

    /// Opens an encoder-level span (several passes); `None` without
    /// `TIMESTAMP_QUERY_INSIDE_ENCODERS`. Close it with [`Self::close`].
    pub(crate) fn open(&mut self, encoder: &mut wgpu::CommandEncoder, label: &str) -> Option<u32> {
        if !self.inside_encoders {
            return None;
        }
        let first = self.next(label, None)?;
        encoder.write_timestamp(&self.set, first);
        Some(first)
    }

    pub(crate) fn close(&self, encoder: &mut wgpu::CommandEncoder, span: Option<u32>) {
        if let Some(first) = span {
            encoder.write_timestamp(&self.set, first + 1);
        }
    }

    /// Resolves this encoder's spans into a free readback; call last before `finish`.
    pub(crate) fn resolve(&mut self, encoder: &mut wgpu::CommandEncoder) {
        let count = self.labels.len() as u32 * 2;
        if count == 0 {
            return;
        }
        let Some(slot) = self
            .ring
            .iter_mut()
            .find(|slot| slot.state.load(Ordering::Acquire) == FREE)
        else {
            self.labels.clear();
            return;
        };
        encoder.resolve_query_set(&self.set, 0..count, &self.resolve, 0);
        encoder.copy_buffer_to_buffer(&self.resolve, 0, &slot.buffer, 0, u64::from(count) * 8);
        slot.labels.clear();
        slot.labels.append(&mut self.labels);
        slot.state.store(RESOLVED, Ordering::Release);
    }

    /// Maps readbacks resolved by the submitted encoder, harvests completed
    /// ones without blocking and appends totals once per second.
    pub(crate) fn submitted(&mut self, gpu: &Gpu) {
        for slot in &self.ring {
            if slot.state.load(Ordering::Acquire) == RESOLVED {
                let state = Arc::clone(&slot.state);
                state.store(MAPPING, Ordering::Release);
                let resolved = ..u64::from(slot.labels.len() as u32 * 2) * 8;
                gpu.queue
                    .map_read(slot.buffer.slice(resolved), move |result| {
                        state.store(if result.is_ok() { READY } else { FREE }, Ordering::Release);
                    });
            }
        }
        // Non-blocking: runs callbacks of completed submissions only.
        let _ = gpu.device.poll(wgpu::PollType::Poll);
        for slot in &mut self.ring {
            if slot.state.load(Ordering::Acquire) != READY {
                continue;
            }
            let range = ..u64::from(slot.labels.len() as u32 * 2) * 8;
            if let Ok(bytes) = slot.buffer.slice(range).get_mapped_range() {
                for (labels, pair) in slot.labels.iter().zip(bytes.as_chunks::<16>().0) {
                    let begin = u64::from_le_bytes(pair[..8].try_into().expect("8-byte chunk"));
                    let end = u64::from_le_bytes(pair[8..].try_into().expect("8-byte chunk"));
                    let ns = (end.saturating_sub(begin) as f64 * self.period_ns) as u64;
                    for label in std::iter::once(&labels.detail).chain(labels.aggregate.as_ref()) {
                        let total = self.totals.entry(Arc::clone(label)).or_default();
                        total.0 = total.0.saturating_add(ns);
                        total.1 += 1;
                    }
                }
            }
            slot.buffer.unmap();
            slot.labels.clear();
            slot.state.store(FREE, Ordering::Release);
        }
        if self.flushed.elapsed() >= FLUSH {
            self.flushed = Instant::now();
            self.flush();
        }
    }

    fn flush(&self) {
        let mut line = format!(
            "{{\"t\":{:.3},\"labels\":{{",
            self.start.elapsed().as_secs_f64()
        );
        for (index, (label, (ns, count))) in self.totals.iter().enumerate() {
            if index > 0 {
                line.push(',');
            }
            json_string(&mut line, label);
            write!(line, ":{{\"ns\":{ns},\"n\":{count}}}").expect("writing to a String succeeds");
        }
        line.push_str("}}\n");
        self.append(&line);
    }

    pub(crate) fn write_layout(&self, renderer: &SceneRenderer, scene: &Scene) {
        let [width, height] = renderer.scene_size;
        let mut line = format!(
            "{{\"layout\":{{\"scene_size\":[{width},{height}],\"output_format\":\"{:?}\",\"bloom\":{},\"snapshot\":{},\"snapshot_target\":",
            renderer.output_format,
            renderer.bloom.is_some(),
            renderer.snapshot.is_some(),
        );
        let snapshot_target = renderer.snapshot.as_ref().map(|snapshot| snapshot.target);
        json_optional_index(&mut line, snapshot_target);

        let mut owners = BTreeMap::new();
        let mut names = BTreeMap::new();
        if let Some(target) = snapshot_target {
            names.insert(target, "snapshot");
        }
        for &target in &renderer.histories {
            names.insert(target, "history");
        }
        for (image, draw) in renderer.images.iter().enumerate() {
            owners.extend(draw.targets.iter().map(|&target| (target, image)));
            if let Some(target) = draw.blend_prefix {
                names.insert(target, "blend_prefix");
            }
        }
        if let Some(snapshot) = &renderer.snapshot {
            for (&image, &target) in &snapshot.groups {
                owners.insert(target, image);
                names.insert(target, "group");
            }
        }
        let bloom_targets = renderer
            .bloom
            .iter()
            .flat_map(crate::bloom::Bloom::timing_targets);
        let targets = renderer
            .targets
            .slots
            .iter()
            .enumerate()
            .filter_map(|(index, target)| {
                let texture = &target.as_ref()?.texture;
                let name = names.get(&index).copied().unwrap_or("scene_target");
                Some((index, name, texture, owners.get(&index).copied()))
            })
            .chain(
                bloom_targets
                    .chain(renderer.particles.timing_targets())
                    .enumerate()
                    .map(|(index, (name, texture))| {
                        (renderer.targets.slots.len() + index, name, texture, None)
                    }),
            );
        line.push_str(",\"targets\":[");
        for (entry, (index, name, texture, owner)) in targets.enumerate() {
            if entry != 0 {
                line.push(',');
            }
            json_target(&mut line, index, name, texture, owner);
        }
        line.push_str("],\"images\":[");
        for (index, (draw, image)) in renderer.images.iter().zip(&scene.images).enumerate() {
            if index != 0 {
                line.push(',');
            }
            write!(line, "{{\"index\":{index},\"name\":").expect("writing to a String succeeds");
            match &image.source {
                ImageSource::AuthoredBase(base) if !base.pipeline.label.is_empty() => {
                    json_string(&mut line, &base.pipeline.label);
                }
                _ => line.push_str("null"),
            }
            line.push_str(",\"size\":[");
            for (axis, side) in image.size.into_iter().enumerate() {
                if axis != 0 {
                    line.push(',');
                }
                if side.is_finite() {
                    write!(line, "{side}").expect("writing to a String succeeds");
                } else {
                    line.push_str("null");
                }
            }
            write!(
                line,
                "],\"pass_count\":{},\"blend\":\"{:?}\",\"blend_pipeline\":{},\"composite_is_identity\":{},\"blend_prefix\":",
                draw.passes.len(),
                image.blend_mode,
                draw.blend,
                draw.composite_is_identity(),
            )
            .expect("writing to a String succeeds");
            json_optional_index(&mut line, draw.blend_prefix);
            write!(line, ",\"crop_plan\":{}}}", draw.crop.is_some())
                .expect("writing to a String succeeds");
        }
        line.push_str("],\"passes\":[");
        let passes = renderer
            .images
            .iter()
            .enumerate()
            .flat_map(|(image, draw)| {
                draw.passes
                    .iter()
                    .enumerate()
                    .map(move |(index, pass)| (image, index, pass))
            });
        for (entry, (image, index, pass)) in passes.enumerate() {
            if entry != 0 {
                line.push(',');
            }
            json_pass(&mut line, renderer, image, index, pass);
        }
        line.push_str("],\"draw_order\":[");
        for (index, command) in renderer.draw_order.iter().enumerate() {
            if index != 0 {
                line.push(',');
            }
            match command {
                SceneDraw::Image(image) => write!(line, "{{\"image\":{image}}}"),
                SceneDraw::GroupMember { group, image } => {
                    write!(line, "{{\"group\":{group},\"image\":{image}}}")
                }
                SceneDraw::Particles { start, len } => {
                    write!(
                        line,
                        "{{\"particles\":{{\"start\":{start},\"len\":{len}}}}}"
                    )
                }
            }
            .expect("writing to a String succeeds");
        }
        line.push_str("],\"bloom_extents\":");
        if let Some(bloom) = &renderer.bloom {
            line.push('{');
            for (index, (name, texture)) in bloom.timing_targets().enumerate() {
                if index != 0 {
                    line.push(',');
                }
                write!(
                    line,
                    "\"{name}\":[{},{}]",
                    texture.width(),
                    texture.height()
                )
                .expect("writing to a String succeeds");
            }
            line.push('}');
        } else {
            line.push_str("null");
        }
        line.push_str("}}\n");
        self.append(&line);
    }

    fn append(&self, line: &str) {
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.sink)
            .and_then(|mut file| file.write_all(line.as_bytes()));
        if let Err(error) = written {
            eprintln!("{ENV}: {}: {error}", self.sink.display());
        }
    }
}

fn json_string(line: &mut String, value: &str) {
    line.push('"');
    for ch in value.chars() {
        match ch {
            '"' => line.push_str("\\\""),
            '\\' => line.push_str("\\\\"),
            '\u{0}'..='\u{1f}' => {
                write!(line, "\\u{:04x}", u32::from(ch)).expect("writing to a String succeeds");
            }
            _ => line.push(ch),
        }
    }
    line.push('"');
}

fn json_optional_index(line: &mut String, index: Option<usize>) {
    if let Some(index) = index {
        write!(line, "{index}").expect("writing to a String succeeds");
    } else {
        line.push_str("null");
    }
}

fn json_target(
    line: &mut String,
    index: usize,
    name: &str,
    texture: &wgpu::Texture,
    owner: Option<usize>,
) {
    write!(
        line,
        "{{\"index\":{index},\"name\":\"{name}\",\"width\":{},\"height\":{},\"format\":\"{:?}\",\"owner_image\":",
        texture.width(),
        texture.height(),
        texture.format(),
    )
    .expect("writing to a String succeeds");
    json_optional_index(line, owner);
    line.push('}');
}

fn json_pass(
    line: &mut String,
    renderer: &SceneRenderer,
    image: usize,
    index: usize,
    pass: &PreparedPass,
) {
    let (kind, output, label) = match pass {
        PreparedPass::Copy { destination, .. } => {
            ("copy", *destination, history_copy_label("", image, index))
        }
        PreparedPass::Native(pass) => (
            "native",
            pass.output,
            native_pass_label("", image, index, native_label(pass.params.v[0][0])),
        ),
        PreparedPass::Authored(pass) => (
            if pass.timing_name.is_some() {
                "authored"
            } else {
                "copy"
            },
            pass.output,
            authored_pass_label(
                "",
                image,
                index,
                pass,
                &renderer.targets[pass.output].texture,
            ),
        ),
    };
    let texture = &renderer.targets[output].texture;
    write!(
        line,
        "{{\"image\":{image},\"pass\":{index},\"kind\":\"{kind}\",\"label\":"
    )
    .expect("writing to a String succeeds");
    json_string(line, &label);
    write!(
        line,
        ",\"output_target\":{output},\"output_extent\":[{},{}]}}",
        texture.width(),
        texture.height(),
    )
    .expect("writing to a String succeeds");
}

pub(super) fn authored_pass_label(
    prefix: &str,
    image: usize,
    index: usize,
    pass: &crate::authored::PreparedPass,
    output: &wgpu::Texture,
) -> String {
    let name = pass.timing_name.as_deref().unwrap_or("source_copy");
    format!(
        "{prefix}authored/img{image}/p{index}/{name}@{}x{}",
        output.width(),
        output.height()
    )
}

pub(super) fn native_pass_label(prefix: &str, image: usize, index: usize, mode: &str) -> String {
    format!("{prefix}native/img{image}/p{index}/{mode}")
}

pub(super) fn history_copy_label(prefix: &str, image: usize, index: usize) -> String {
    format!("{prefix}history_copy/img{image}/p{index}")
}

const NATIVE_LABELS: [&str; 12] = [
    "native_other",
    "godrays_downsample",
    "godrays_cast",
    "godrays_blur_x",
    "godrays_blur_y",
    "godrays_combine",
    "tint",
    "pulse",
    "water_ripple",
    "reflection",
    "color_blend_composite",
    "over_scene",
];

/// Label of a native scene pass by its `scene.wgsl` mode.
pub(crate) fn native_label(mode: f32) -> &'static str {
    NATIVE_LABELS
        .get(mode as u32 as usize)
        .copied()
        .unwrap_or(NATIVE_LABELS[0])
}

#[cfg(test)]
mod tests {
    use super::{Interner, MAX_LABELS, OVERFLOW_LABEL, native_label};
    use std::sync::Arc;

    #[test]
    fn interner_reuses_equal_labels() {
        let mut interner = Interner::default();
        let first = interner.intern("native/img0/p0/tint");
        let same = interner.intern(&String::from("native/img0/p0/tint"));
        let other = interner.intern("native/img1/p0/tint");
        assert!(Arc::ptr_eq(&first, &same));
        assert!(!Arc::ptr_eq(&first, &other));
    }

    #[test]
    fn interner_bounds_details_and_preserves_known_and_static_labels() {
        let mut interner = Interner::default();
        let known = interner.intern("known_detail");
        for index in interner.0.len()..MAX_LABELS {
            let label = format!("detail/{index}");
            assert_eq!(interner.intern(&label).as_ref(), label.as_str());
        }
        assert_eq!(interner.0.len(), MAX_LABELS);

        for index in 0..MAX_LABELS {
            let label = format!("excess/{index}");
            assert_eq!(interner.intern(&label).as_ref(), OVERFLOW_LABEL, "{label}");
            assert_eq!(interner.0.len(), MAX_LABELS, "after {label}");
        }
        assert!(Arc::ptr_eq(&known, &interner.intern("known_detail")));
        assert_eq!(interner.intern("authored").as_ref(), "authored");
        let aggregate = native_label(8.0);
        assert_eq!(interner.intern(aggregate).as_ref(), aggregate);
    }
}
