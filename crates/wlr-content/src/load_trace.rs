//! Opt-in timing of scene startup through the first output present.

use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

use serde_json::{Map, Value, json};

static STARTED: OnceLock<Option<Instant>> = OnceLock::new();
static RECORDING: AtomicBool = AtomicBool::new(false);
static TOTALS: [Accumulator; Phase::ALL.len()] = [const { Accumulator::new() }; Phase::ALL.len()];

/// A unit of startup work. Nested spans report inclusive time.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub enum Phase {
    Json,
    PackageRead,
    TextureDecode,
    TextureDecodeLz4,
    TextureDecodeImage,
    TextureDecodeBc,
    TexturePrefetch,
    TexturePrefetchHit,
    TexturePrefetchWait,
    TexturePrefetchMiss,
    /// Reading and verifying one decoded image from the disk cache.
    TextureCacheRead,
    TextureCacheHit,
    TextureCacheMiss,
    /// An entry the store or the length check refused.
    TextureCacheReject,
    ShaderPrepare,
    ShaderCompile,
    ShaderCompileDedup,
    ShaderPrefetch,
    ShaderPrefetchHit,
    ShaderPrefetchWait,
    ShaderPrefetchMiss,
    /// Reading and decoding one shader answer from the disk cache.
    ShaderCacheRead,
    ShaderCacheHit,
    ShaderCacheMiss,
    /// An entry the store or the answer decoding refused.
    ShaderCacheReject,
    Particles,
    Puppet,
    Text,
    GpuTexture,
    GpuShaderModule,
    /// Building one pipeline. Pipelines are built on several threads: the total is
    /// their work, not the time the load waits.
    GpuPipeline,
    /// A shader pair whose compiled pipelines the pipeline store held.
    GpuPipelineCacheHit,
    GpuPipelineCacheMiss,
}

impl Phase {
    const ALL: [Self; 33] = [
        Self::Json,
        Self::PackageRead,
        Self::TextureDecode,
        Self::TextureDecodeLz4,
        Self::TextureDecodeImage,
        Self::TextureDecodeBc,
        Self::TexturePrefetch,
        Self::TexturePrefetchHit,
        Self::TexturePrefetchWait,
        Self::TexturePrefetchMiss,
        Self::TextureCacheRead,
        Self::TextureCacheHit,
        Self::TextureCacheMiss,
        Self::TextureCacheReject,
        Self::ShaderPrepare,
        Self::ShaderCompile,
        Self::ShaderCompileDedup,
        Self::ShaderPrefetch,
        Self::ShaderPrefetchHit,
        Self::ShaderPrefetchWait,
        Self::ShaderPrefetchMiss,
        Self::ShaderCacheRead,
        Self::ShaderCacheHit,
        Self::ShaderCacheMiss,
        Self::ShaderCacheReject,
        Self::Particles,
        Self::Puppet,
        Self::Text,
        Self::GpuTexture,
        Self::GpuShaderModule,
        Self::GpuPipeline,
        Self::GpuPipelineCacheHit,
        Self::GpuPipelineCacheMiss,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::PackageRead => "package-read",
            Self::TextureDecode => "texture-decode",
            Self::TextureDecodeLz4 => "texture-decode-lz4",
            Self::TextureDecodeImage => "texture-decode-image",
            Self::TextureDecodeBc => "texture-decode-bc",
            Self::TexturePrefetch => "texture-prefetch",
            Self::TexturePrefetchHit => "texture-prefetch-hit",
            Self::TexturePrefetchWait => "texture-prefetch-wait",
            Self::TexturePrefetchMiss => "texture-prefetch-miss",
            Self::TextureCacheRead => "texture-cache-read",
            Self::TextureCacheHit => "texture-cache-hit",
            Self::TextureCacheMiss => "texture-cache-miss",
            Self::TextureCacheReject => "texture-cache-reject",
            Self::ShaderPrepare => "shader-prepare",
            Self::ShaderCompile => "shader-compile",
            Self::ShaderCompileDedup => "shader-compile-dedup",
            Self::ShaderPrefetch => "shader-prefetch",
            Self::ShaderPrefetchHit => "shader-prefetch-hit",
            Self::ShaderPrefetchWait => "shader-prefetch-wait",
            Self::ShaderPrefetchMiss => "shader-prefetch-miss",
            Self::ShaderCacheRead => "shader-cache-read",
            Self::ShaderCacheHit => "shader-cache-hit",
            Self::ShaderCacheMiss => "shader-cache-miss",
            Self::ShaderCacheReject => "shader-cache-reject",
            Self::Particles => "particles",
            Self::Puppet => "puppet",
            Self::Text => "text",
            Self::GpuTexture => "gpu-texture",
            Self::GpuShaderModule => "gpu-shader-module",
            Self::GpuPipeline => "gpu-pipeline",
            Self::GpuPipelineCacheHit => "gpu-pipeline-cache-hit",
            Self::GpuPipelineCacheMiss => "gpu-pipeline-cache-miss",
        }
    }
}

struct Accumulator {
    count: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
}

impl Accumulator {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            total_ns: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
        }
    }

    fn record(&self, ns: u64) {
        self.total_ns.fetch_add(ns, Relaxed);
        self.max_ns.fetch_max(ns, Relaxed);
        self.count.fetch_add(1, Relaxed);
    }

    fn summary(&self) -> Value {
        json!({
            "count": self.count.load(Relaxed),
            "total_ms": self.total_ns.load(Relaxed) as f64 / 1_000_000.0,
            "max_ms": self.max_ns.load(Relaxed) as f64 / 1_000_000.0,
        })
    }
}

/// Reads `WLR_LOAD_TRACE` and sets the process epoch. Call at the start of `main`.
pub fn start() {
    STARTED.get_or_init(|| {
        if !std::env::var_os("WLR_LOAD_TRACE").is_some_and(|value| value != "0") {
            return None;
        }
        let started = Instant::now();
        emit_mark("main", 0.0);
        RECORDING.store(true, Relaxed);
        Some(started)
    });
}

/// Emits a startup milestone while tracing is active.
pub fn mark(name: &str) {
    if RECORDING.load(Relaxed)
        && let Some(Some(started)) = STARTED.get()
    {
        emit_mark(name, started.elapsed().as_secs_f64() * 1000.0);
    }
}

/// Records elapsed time on drop when load tracing is active.
#[must_use = "bind the span to keep timing until the end of the scope"]
pub struct Span(Option<(Phase, Instant)>);

/// Starts timing one phase. The disabled path only checks the recording flag.
#[inline]
pub fn span(phase: Phase) -> Span {
    Span(RECORDING.load(Relaxed).then(|| (phase, Instant::now())))
}

/// Records an occurrence without contributing duration.
pub fn count(phase: Phase) {
    if RECORDING.load(Relaxed) {
        TOTALS[phase as usize].record(0);
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some((phase, started)) = self.0 {
            let ns = started.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
            TOTALS[phase as usize].record(ns);
        }
    }
}

/// Reports the first presented scene frame and finalizes startup tracing once.
pub fn first_present(presented_at: Instant) {
    if !RECORDING.load(Relaxed) {
        return;
    }
    let Some(Some(started)) = STARTED.get() else {
        return;
    };
    if !RECORDING.swap(false, Relaxed) {
        return;
    }
    emit_mark(
        "first-present",
        presented_at.duration_since(*started).as_secs_f64() * 1000.0,
    );
    #[cfg(target_os = "linux")]
    let rss_hwm_kib = linux_rss_hwm_kib();
    #[cfg(not(target_os = "linux"))]
    let rss_hwm_kib = None;
    if let Ok(record) = format_summary(&TOTALS, rss_hwm_kib) {
        emit(record);
    }
}

fn emit_mark(name: &str, t_ms: f64) {
    emit(json!({"mark": name, "t_ms": t_ms}));
}

fn emit(record: impl std::fmt::Display) {
    let _ = writeln!(std::io::stderr().lock(), "load-trace {record}");
}

#[derive(serde::Serialize)]
struct Summary {
    summary: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rss_hwm_kib: Option<u64>,
}

fn format_summary(
    totals: &[Accumulator; Phase::ALL.len()],
    rss_hwm_kib: Option<u64>,
) -> Result<String, serde_json::Error> {
    let summary = Phase::ALL
        .into_iter()
        .map(|phase| (phase.name().into(), totals[phase as usize].summary()))
        .collect();
    serde_json::to_string(&Summary {
        summary,
        rss_hwm_kib,
    })
}

#[cfg(target_os = "linux")]
fn linux_rss_hwm_kib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))?;
    line.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_summary_records_count_total_and_max() {
        let totals = [const { Accumulator::new() }; Phase::ALL.len()];
        let texture = &totals[Phase::TextureDecode as usize];
        texture.record(1_250_000);
        texture.record(3_000_000);
        texture.record(750_000);

        let encoded = format_summary(&totals, Some(42)).expect("serialize summary");
        let record: Value = serde_json::from_str(&encoded).expect("valid JSON summary");
        assert_eq!(
            record["summary"]["texture-decode"],
            json!({"count": 3, "total_ms": 5.0, "max_ms": 3.0})
        );
        assert_eq!(record["rss_hwm_kib"], 42);
        let encoded = format_summary(&totals, None).expect("serialize summary without RSS");
        assert!(!encoded.contains("rss_hwm_kib"));
    }
}
