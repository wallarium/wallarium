//! Whether a make-before-break candidate generation of a Shared group fits
//! next to the running one, and the memory watch while it prepares
//! (decisions `shared/group-make-before-break`, `shared/group-candidate-fit`).
//!
//! Every budget comes from the live system through the readings adapter
//! `wlr_host_env::memory` (decision `platform/host-memory-readings`):
//! `MemAvailable`/`MemTotal`, memory pressure, the running generation's PSS
//! (its root and process tree) and GPU memory (its DRM clients), and the free
//! VRAM of a discrete card. Here lives only the policy: the formulas and what
//! an unknown reading means — always the safe side (break-before-make, or the
//! 1 GiB floor for an unknown weight). The kernel roots are injected
//! ([`Roots`]) so tests run on fixture files.
//!
//! Nothing here runs in the steady state: the estimate runs once per switch,
//! the watch ([`FitMonitor`]) only while its owner keeps a candidate and at
//! most once per [`POLL_INTERVAL`].

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use wlr_host_env::memory::{self, Roots, SystemMemory};
use wlr_platform::SurfaceSize;

use super::group_runtime::CandidateFit;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// Fixed part of a generation of another project, estimated from measurements.
pub(crate) const BASE_BYTES: u64 = 105 * MIB;
/// Render targets per member, in `W·H·8` units, estimated from measurements.
pub(crate) const TARGETS_PER_MEMBER: u64 = 7;
/// Fixed working memory of the CPU (h264) video decoder on top of its frame
/// queue, estimated from measurements.
pub(crate) const VIDEO_DECODER_BYTES: u64 = 90 * MIB;
/// Frames the CPU decoder keeps internally, in `W·H·1.5` units, calibrated
/// from measurements: decoder = `VIDEO_DECODER_BYTES + 32·W·H·1.5`.
pub(crate) const VIDEO_DECODER_FRAMES: u64 = 32;
/// Live SceneScript worker of a scene with scripts (decision
/// `shared/live-scenescript-in-shared`), RAM only. The heaviest corpus scene with live
/// scripts (3122339805, 190 layers) peaks at 9.3 MiB PSS and 15.0 MiB VmHWM,
/// Knight (3412342109) at 2.7 MiB PSS. Twice the highest VmHWM covers heavier
/// scenes outside the corpus; it stays far below the QuickJS heap limit
/// (64 MiB, `wlr_script::SceneLimits`), which no corpus scene approaches.
pub(crate) const SCRIPT_WORKER_BYTES: u64 = 32 * MIB;
/// Decoded frames a video generation queues (`wlr-video` `QUEUED_FRAMES`).
pub(crate) const VIDEO_QUEUED_FRAMES: u64 = 16;
/// A Web generation with one view: its worker and the whole browser (browser,
/// GPU, renderer, zygotes and network processes). One 2560x1440 output of a
/// plain clock page measured 620.1 MiB PSS in total; rounded up (decision
/// `shared/web-groups`, which a measurement of a running group refines).
pub(crate) const WEB_INSTANCE_BYTES: u64 = 640 * MIB;
/// Each further distinct viewport of a Web generation: one more view, whose
/// renderer measured 126.4 MiB PSS in the same run; rounded up.
pub(crate) const WEB_VIEW_BYTES: u64 = 128 * MIB;
/// Weight of a generation that could not be read or estimated, unless the
/// known part of the running one weighs more.
pub(crate) const FALLBACK_FLOOR_BYTES: u64 = GIB;
/// Least memory left over for the rest of the system.
pub(crate) const RESERVE_FLOOR_BYTES: u64 = GIB;
/// `some avg10` of memory pressure above which no second generation starts.
pub(crate) const PRESSURE_LIMIT: f64 = 10.0;
/// Minimum interval between two reads of the memory watch.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Upper bound of loose `.tex` files read for one project.
const MAX_TEXTURES: usize = 4096;
const MAX_SCAN_DEPTH: usize = 8;

/// `max(1 GiB, 5 % of MemTotal)`.
pub(crate) fn reserve(memory: SystemMemory) -> u64 {
    RESERVE_FLOOR_BYTES.max(memory.total / 20)
}

/// Weight of a generation: RAM (or the UMA pool) and the part resident in a
/// discrete card's VRAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Need {
    pub(crate) bytes: u64,
    pub(crate) gpu: u64,
}

/// What is known of the running generation's weight:
/// `PSS(root and its tree) + GPU_total(root)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Fact {
    /// The sum of the parts that were read.
    pub(crate) known: Need,
    /// Both parts were read in full: no error and nothing truncated.
    pub(crate) complete: bool,
}

impl Fact {
    /// The weight to plan with: the fact when complete, otherwise the
    /// known part raised to at least [`FALLBACK_FLOOR_BYTES`].
    fn need(self) -> Need {
        if self.complete {
            self.known
        } else {
            floor(self.known)
        }
    }
}

fn floor(known: Need) -> Need {
    Need {
        bytes: known.bytes.max(FALLBACK_FLOOR_BYTES),
        gpu: known.gpu,
    }
}

/// Reads the running generation rooted at `root`. A part that fails to read
/// or comes back truncated leaves the fact incomplete; a failed GPU reading
/// is unknown, not zero.
pub(crate) fn running_fact(roots: &Roots, root: u32) -> Fact {
    let tree = memory::process_tree_memory(roots, root);
    let gpu = memory::process_gpu_memory(roots, root);
    let complete = tree.as_ref().is_ok_and(|tree| !tree.truncated)
        && gpu.as_ref().is_ok_and(|gpu| !gpu.truncated);
    let pss = tree.map_or(0, |tree| tree.pss());
    let (total, vram) = gpu.map_or((0, 0), |gpu| (gpu.total, gpu.vram));
    Fact {
        known: Need {
            bytes: pss.saturating_add(total),
            gpu: vram,
        },
        complete,
    }
}

/// What decides the weight of another project's generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectShape {
    /// Physical extent of every member's surface.
    pub(crate) members: Vec<[u32; 2]>,
    /// What the generation shows, by kind.
    pub(crate) content: Content,
}

/// The kind-specific part of a [`ProjectShape`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Content {
    /// A scene with loose textures.
    Scene {
        /// Storage extent of every texture (RGBA8 on the GPU after decoding).
        textures: Vec<[u32; 2]>,
        /// The scene runs live SceneScript: its generation has its own
        /// script worker next to the running one's.
        scripts: bool,
    },
    /// A video. Only the formula reads it: the switch does not read the frame
    /// extent of a video project and weighs it as an unknown one.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the switch reads no video frame extent")
    )]
    Video {
        /// Frame extent of the video.
        frame: [u32; 2],
    },
    /// A web page in one browser.
    Web {
        /// Distinct viewports of the members (physical extent and scale):
        /// the browser keeps one view for each.
        views: usize,
    },
}

impl ProjectShape {
    /// A Scene project shown on surfaces of `members`.
    pub(crate) fn scene(members: &[SurfaceSize], textures: Vec<[u32; 2]>, scripts: bool) -> Self {
        Self {
            members: extents(members),
            content: Content::Scene { textures, scripts },
        }
    }

    /// A Web project shown on surfaces of `members`.
    pub(crate) fn web(members: &[SurfaceSize]) -> Self {
        let views: BTreeSet<_> = members
            .iter()
            .map(|size| (size.physical.width, size.physical.height, size.scale120))
            .collect();
        Self {
            members: extents(members),
            content: Content::Web { views: views.len() },
        }
    }
}

fn extents(members: &[SurfaceSize]) -> Vec<[u32; 2]> {
    members
        .iter()
        .map(|size| [size.physical.width, size.physical.height])
        .collect()
}

fn area(extent: [u32; 2]) -> u64 {
    u64::from(extent[0]) * u64::from(extent[1])
}

/// The render targets of the members, `Σ members W·H·8·k`, plus by kind:
/// - Scene: `base + Σ textures w·h·bpp·4/3`, plus the script worker of a
///   scene with live scripts;
/// - Video: `base + queued frames × W·H·1.5 + decoder`;
/// - Web: one browser with its first view and one more view for each further
///   distinct viewport, `instance + (views − 1) × view`.
///
/// Textures, video frames and targets are on the GPU. The targets are counted
/// for Web too, although the measured instance already holds part of them:
/// overestimating is the safe side.
pub(crate) fn shape_need(shape: &ProjectShape) -> Need {
    let targets: u64 = shape
        .members
        .iter()
        .map(|&extent| area(extent) * 8 * TARGETS_PER_MEMBER)
        .sum();
    let (host, gpu) = match &shape.content {
        Content::Scene { textures, scripts } => {
            let textures: u64 = textures
                .iter()
                .map(|&extent| area(extent) * 4 * 4 / 3)
                .sum();
            let worker = if *scripts { SCRIPT_WORKER_BYTES } else { 0 };
            (BASE_BYTES + worker, textures)
        }
        Content::Video { frame } => {
            let frames = (VIDEO_QUEUED_FRAMES + VIDEO_DECODER_FRAMES) * area(*frame) * 3 / 2
                + VIDEO_DECODER_BYTES;
            (BASE_BYTES, frames)
        }
        Content::Web { views } => (
            WEB_INSTANCE_BYTES + views.saturating_sub(1) as u64 * WEB_VIEW_BYTES,
            0,
        ),
    };
    Need {
        bytes: host + gpu + targets,
        gpu: gpu + targets,
    }
}

/// Which generation the candidate is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Candidate {
    /// The same project (members, fps and the like change): it weighs what
    /// the running generation weighs.
    SameProject,
    /// Another project, with its shape when it could be read.
    Other(Option<ProjectShape>),
}

/// The estimate: the candidate's weight against `MemAvailable` with a reserve,
/// against free VRAM of a discrete card, and memory pressure. A reading that
/// fails (`Unsupported` outside Linux included) answers `Exceeds`, so the
/// switch falls back to break-before-make; only a kernel without PSI or a
/// machine without a discrete card skips that check.
pub(crate) fn assess(roots: &Roots, root: Option<u32>, candidate: &Candidate) -> CandidateFit {
    let system = match memory::system_memory(roots) {
        Ok(system) => system,
        Err(error) => return exceeds(format!("system memory unreadable: {error}")),
    };
    match memory::memory_pressure(roots) {
        Ok(None) => {}
        Ok(Some(pressure)) if pressure.some_avg10 > PRESSURE_LIMIT => {
            return exceeds(format!(
                "memory pressure some avg10 {} > {PRESSURE_LIMIT}",
                pressure.some_avg10
            ));
        }
        Ok(Some(_)) => {}
        Err(error) => return exceeds(format!("memory pressure unreadable: {error}")),
    }
    let fact = root.map_or_else(Fact::default, |root| running_fact(roots, root));
    let need = match candidate {
        Candidate::SameProject => fact.need(),
        Candidate::Other(Some(shape)) => shape_need(shape),
        Candidate::Other(None) => floor(fact.known),
    };
    let reserve = reserve(system);
    let wanted = with_headroom(need.bytes).saturating_add(reserve);
    if wanted > system.available {
        return exceeds(format!(
            "need {} MiB ×1.25 + reserve {} MiB > MemAvailable {} MiB",
            need.bytes / MIB,
            reserve / MIB,
            system.available / MIB
        ));
    }
    match memory::discrete_vram(roots) {
        Ok(None) => {}
        Ok(Some(vram)) if with_headroom(need.gpu) > vram.free() => {
            return exceeds(format!(
                "GPU need {} MiB ×1.25 > free VRAM {} MiB",
                need.gpu / MIB,
                vram.free() / MIB
            ));
        }
        Ok(Some(_)) => {}
        Err(error) => return exceeds(format!("VRAM unreadable: {error}")),
    }
    CandidateFit::Fits
}

fn with_headroom(bytes: u64) -> u64 {
    bytes.saturating_add(bytes / 4)
}

fn exceeds(reason: String) -> CandidateFit {
    CandidateFit::Exceeds { reason }
}

/// Memory watch of one preparing candidate: it is refused once `MemAvailable`
/// drops below the reserve. The owner keeps it with the candidate and drops
/// it with the candidate, so nothing is read in the steady state.
#[derive(Debug)]
pub(crate) struct FitMonitor {
    roots: Roots,
    last: Option<Instant>,
    verdict: bool,
}

impl FitMonitor {
    pub(crate) fn new(roots: Roots) -> Self {
        Self {
            roots,
            last: None,
            verdict: true,
        }
    }

    /// `false`: memory ran below the reserve, refuse the candidate
    /// (break-before-make). Reads system memory at most once per
    /// [`POLL_INTERVAL`]; between reads it repeats the last verdict. A failed
    /// reading does not refuse: the candidate already passed [`assess`], and
    /// one failed read is no reason to kill its preparation.
    pub(crate) fn memory_ok(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < POLL_INTERVAL)
        {
            return self.verdict;
        }
        self.last = Some(now);
        self.verdict = memory::system_memory(&self.roots)
            .map_or(true, |system| system.available >= reserve(system));
        self.verdict
    }
}

/// Storage extents of the loose `.tex` files of a Scene project directory.
/// `None` when the project ships a package (`wlr_content::PACKAGE_NAMES`),
/// whose entries this does not list, or a file could not be read.
pub(crate) fn loose_textures(project: &Path) -> Option<Vec<[u32; 2]>> {
    if wlr_content::PACKAGE_NAMES
        .iter()
        .any(|name| project.join(name).exists())
    {
        return None;
    }
    let mut found = Vec::new();
    let mut queue = vec![(project.to_path_buf(), 0)];
    while let Some((dir, depth)) = queue.pop() {
        for entry in fs::read_dir(&dir).ok()?.flatten() {
            let kind = entry.file_type().ok()?;
            let path = entry.path();
            if kind.is_dir() && depth < MAX_SCAN_DEPTH {
                queue.push((path, depth + 1));
            } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "tex") {
                if found.len() >= MAX_TEXTURES {
                    return None;
                }
                found.push(tex_storage(&path)?);
            }
        }
    }
    Some(found)
}

/// Storage extent of a TEX file, read from its fixed header only
/// (`wlr_content::read_texture_storage`).
fn tex_storage(path: &Path) -> Option<[u32; 2]> {
    use std::io::Read;
    let mut header = Vec::with_capacity(wlr_content::TEXTURE_STORAGE_HEADER_BYTES);
    fs::File::open(path)
        .ok()?
        .take(wlr_content::TEXTURE_STORAGE_HEADER_BYTES as u64)
        .read_to_end(&mut header)
        .ok()?;
    let asset = path.to_string_lossy();
    wlr_content::read_texture_storage(&header, &asset, wlr_content::Limits::default())
        .ok()
        .map(|storage| storage.storage)
}

#[cfg(test)]
#[path = "../tests/manager/group_fit.rs"]
mod tests;
