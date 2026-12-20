//! Explicit Shared scene group: one source, state computed once, shown on one
//! to four outputs. An independent output is the same host with one output.
//!
//! Each output is a participant: its own Platform thread acquires, composes
//! from the shared source under its lock and presents inline. There is no
//! source thread, no frame channel and no polling. Outputs join and leave
//! without restarting the group; a lost or reconnected surface keeps its
//! participant. A driver present can still serialize this device internally;
//! this is application-level scheduling, not a guarantee about driver or
//! compositor progress.
pub(crate) use producer::GroupStart;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
pub(crate) use video::VideoStart;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use web::tests::retire_managed_browser;
pub(crate) use web::{WebCompletion, WebStart, upload_web_paint};
use wlr_platform::{OutputMode, PointerPolicy, StopToken};
use wlr_render::RenderError;

mod canvas;
pub(crate) mod clock;
mod group;
mod logic;
mod managed_control;
mod measurement;
mod output;
mod producer;
pub(crate) mod single;
mod source;
mod video;
mod web;
mod web_views;
use clock::SourceClock;
use logic::Budget;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct View {
    pub size: [u32; 2],
    pub max_fps: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackgroundView {
    pub name: String,
    pub max_fps: u32,
    pub fps_mode: wlr_platform::FpsMode,
}

struct OutputSpec {
    mode: OutputMode,
    max_fps: u32,
    fps_mode: wlr_platform::FpsMode,
    backend: crate::output_sink::Backend,
    /// Ends this unmanaged participant early (bench: an output leaving
    /// mid-run); a managed participant uses its member stop instead.
    stop: Option<StopToken>,
    /// Holds this participant back until it is stopped (bench: an output
    /// added mid-run). Output 0 always starts with the group.
    gate: Option<StopToken>,
}

struct Completion {
    result: Result<(), RenderError>,
    measurement: Option<measurement::Run>,
    cleanup_clean: bool,
    summary: Summary,
}

struct Summary {
    totals: Totals,
    members: usize,
    uploads: Option<u64>,
}
impl Summary {
    fn emit(&self, failed: bool) {
        let totals = &self.totals;
        eprintln!(
            "{}",
            serde_json::json!({
                "event": "shared-mirror-summary",
                "source_services": totals.services,
                "source_productions": totals.productions,
                "effect_passes": totals.effect_passes,
                "particle_snapshots": totals.particle_snapshots,
                "compositions": totals.compositions,
                "bloom_processings": totals.bloom_processings,
                "output_scene_compositions": &totals.output_compositions[..self.members],
                "output_queue_submissions": &totals.output_submissions[..self.members],
                "native_presented_not_scanout": &totals.native_presented[..self.members],
                "source_uploads": self.uploads,
                "failed": failed,
                "gpu_budget": "scene plus estimated four WSI buffers per output; driver allocation count unknown",
            })
        );
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Totals {
    services: u64,
    productions: u64,
    effect_passes: u64,
    particle_snapshots: u64,
    compositions: u64,
    bloom_processings: u64,
    output_compositions: [u64; 4],
    output_submissions: [u64; 4],
    native_presented: [u64; 4],
}

fn add_count(total: &mut u64, amount: u64) -> Result<(), RenderError> {
    *total = total
        .checked_add(amount)
        .ok_or_else(|| invalid("shared host counter overflow"))?;
    Ok(())
}

fn invalid(message: &str) -> RenderError {
    RenderError::Input(message.into())
}

/// Runs two to four independently paced preview windows for at most twenty seconds.
/// The existing project/script/audio construction supplies exactly one source.
/// No desktop assignment, manager protocol or automatic grouping is changed.
pub(crate) fn run_bounded<'start>(
    start: impl Into<GroupStart<'start>>,
    gpu: single::EarlyGpu,
    views: Vec<View>,
    duration: Duration,
    presentation_mode: crate::presentation::Mode,
) -> anyhow::Result<()> {
    run_outputs(
        start.into(),
        gpu,
        preview_outputs(views),
        duration,
        presentation_mode,
        None,
    )
}

/// Runs finite background surfaces on explicitly named outputs using the same
/// source and native lanes as preview. This does not persist any assignment.
pub(crate) fn run_background<'start>(
    start: impl Into<GroupStart<'start>>,
    gpu: single::EarlyGpu,
    views: Vec<BackgroundView>,
    duration: Duration,
    presentation_mode: crate::presentation::Mode,
) -> anyhow::Result<()> {
    run_outputs(
        start.into(),
        gpu,
        background_outputs(views),
        duration,
        presentation_mode,
        None,
    )
}

pub(crate) fn run_measured<'start>(
    start: impl Into<GroupStart<'start>>,
    gpu: single::EarlyGpu,
    views: Vec<View>,
    mode: crate::presentation::Mode,
    source_binding: &str,
) -> anyhow::Result<()> {
    run_outputs(
        start.into(),
        gpu,
        preview_outputs(views),
        Duration::from_secs(180),
        mode,
        Some(source_binding),
    )
}

pub(crate) fn run_background_measured<'start>(
    start: impl Into<GroupStart<'start>>,
    gpu: single::EarlyGpu,
    views: Vec<BackgroundView>,
    mode: crate::presentation::Mode,
    source_binding: &str,
) -> anyhow::Result<()> {
    run_outputs(
        start.into(),
        gpu,
        background_outputs(views),
        Duration::from_secs(180),
        mode,
        Some(source_binding),
    )
}

/// Bench only: the unmodified host on synthetic vblank outputs.
#[cfg(feature = "bench")]
pub(crate) struct SimOutput {
    pub max_fps: u32,
    pub fps_mode: wlr_platform::FpsMode,
    pub display: Arc<wlr_platform::sim::SimDisplay>,
    /// `(join, leave)`: the output joins the running group when `join` is
    /// stopped and leaves it when `leave` is stopped.
    pub hotplug: Option<(StopToken, StopToken)>,
}

/// Bench only: the unmodified host on synthetic vblank outputs.
#[cfg(feature = "bench")]
pub(crate) fn run_sim<'start>(
    start: impl Into<GroupStart<'start>>,
    outputs: Vec<SimOutput>,
    duration: Duration,
    mode: crate::presentation::Mode,
) -> anyhow::Result<()> {
    let outputs: Vec<_> = outputs
        .into_iter()
        .enumerate()
        .map(|(index, output)| {
            let (gate, stop) = output
                .hotplug
                .map_or((None, None), |(join, leave)| (Some(join), Some(leave)));
            OutputSpec {
                mode: OutputMode::Background {
                    output: format!("sim-{index}"),
                },
                max_fps: output.max_fps,
                fps_mode: output.fps_mode,
                backend: crate::output_sink::Backend::Sim(output.display),
                stop,
                gate,
            }
        })
        .collect();
    validate_common_outputs(&outputs)?;
    run_outputs_inner(
        start.into(),
        single::EarlyGpu::inline(),
        outputs,
        Some(duration),
        mode,
        None,
        None,
    )
}

fn preview_outputs(views: Vec<View>) -> Vec<OutputSpec> {
    views
        .into_iter()
        .map(|view| OutputSpec {
            mode: OutputMode::Preview {
                width: view.size[0],
                height: view.size[1],
            },
            max_fps: view.max_fps,
            // A preview window has no single output refresh to divide.
            fps_mode: wlr_platform::FpsMode::Cap,
            backend: crate::output_sink::Backend::Native,
            stop: None,
            gate: None,
        })
        .collect()
}

fn background_outputs(views: Vec<BackgroundView>) -> Vec<OutputSpec> {
    views
        .into_iter()
        .map(|view| OutputSpec {
            mode: OutputMode::Background { output: view.name },
            max_fps: view.max_fps,
            fps_mode: view.fps_mode,
            backend: crate::output_sink::Backend::Native,
            stop: None,
            gate: None,
        })
        .collect()
}

fn run_outputs(
    start: GroupStart<'_>,
    gpu: single::EarlyGpu,
    outputs: Vec<OutputSpec>,
    duration: Duration,
    presentation_mode: crate::presentation::Mode,
    measurement_binding: Option<&str>,
) -> anyhow::Result<()> {
    if measurement_binding.is_some() {
        validate_measurement_outputs(&outputs, duration)?;
    } else {
        validate_outputs(&outputs, duration)?;
    }
    if start.management().is_some() {
        return Err(invalid("bounded mirror does not support managed scene activation").into());
    }
    run_outputs_inner(
        start,
        gpu,
        outputs,
        Some(duration),
        presentation_mode,
        measurement_binding,
        None,
    )
}

/// Runs a manager-owned group.
pub(crate) fn run_managed(
    start: GroupStart<'_>,
    gpu: single::EarlyGpu,
    views: Vec<BackgroundView>,
    mode: crate::presentation::Mode,
    managed: Managed,
) -> anyhow::Result<()> {
    let outputs = background_outputs(views);
    validate_common_outputs(&outputs)?;
    if start.management().is_none() {
        return Err(invalid("managed group requires source control").into());
    }
    run_outputs_inner(start, gpu, outputs, None, mode, None, Some(managed))
}

/// What only a manager-owned group has.
pub(crate) struct Managed {
    pub(crate) control: Arc<crate::manager_runtime::group_runtime::Control>,
    /// The source's effective user property values; the source applies the
    /// manager's `set-property` changes to them as an independent worker does.
    pub(crate) properties: crate::live_properties::LiveProperties,
    /// The group's playback rate.
    pub(crate) rate: wlr_control::protocol::PlaybackRate,
    /// The root's pointer policy: surface-local for a Web group with pointer
    /// input on, whose source takes each output's events in that output's
    /// view (decision `shared/web-groups`); Scene and Video groups pass input
    /// through.
    pub(crate) pointer_policy: PointerPolicy,
}

fn run_outputs_inner(
    start: GroupStart<'_>,
    gpu: single::EarlyGpu,
    outputs: Vec<OutputSpec>,
    duration: Option<Duration>,
    presentation_mode: crate::presentation::Mode,
    measurement_binding: Option<&str>,
    managed: Option<Managed>,
) -> anyhow::Result<()> {
    let started = Instant::now();
    let (managed, properties, rate, surface_pointer) = match managed {
        Some(Managed {
            control,
            properties,
            rate,
            pointer_policy,
        }) => (
            group::Control::ManagedGroup(control),
            Some(properties),
            rate,
            single::surface_pointer(pointer_policy, start.stop()),
        ),
        None => (
            group::Control::UnmanagedGroup,
            None,
            wlr_control::protocol::PlaybackRate::NORMAL,
            None,
        ),
    };
    let measurement = measurement_binding
        .map(|binding| measurement::Run::new(binding, outputs.len()))
        .transpose()?;
    // Adapter selection precedes surfaces. Every surface must explicitly admit
    // this adapter and the common encoded UNORM format before source activation.
    let adapter = gpu.adapter()?;
    group::run(
        start,
        outputs,
        group::Setup {
            started,
            duration,
            mode: presentation_mode,
            adapter,
            budget: Arc::new(Mutex::new(Budget::default())),
            measurement,
            control: managed,
            properties,
            rate,
            clock: single::ClockPolicy::GROUP,
            surface_pointer,
            #[cfg(all(test, feature = "bench"))]
            last_presented: None,
        },
        None,
    )
    .map(|_| ())
}

/// Shortest bounded mirror run.
const MIRROR_DURATION_MIN: Duration = Duration::from_millis(100);
/// Longest bounded mirror run on background outputs, as long as an independent `background`.
const BACKGROUND_DURATION_LIMIT: Duration = Duration::from_secs(3600);
/// Longest bounded mirror run in preview windows, as long as a Web `preview`.
const PREVIEW_DURATION_LIMIT: Duration = Duration::from_secs(20);

/// The one bound of a mirror run's duration: on background outputs
/// (`background`) up to an hour, in preview windows up to 20 seconds.
pub(crate) fn mirror_duration(background: bool, duration: Duration) -> Result<(), RenderError> {
    let limit = if background {
        BACKGROUND_DURATION_LIMIT
    } else {
        PREVIEW_DURATION_LIMIT
    };
    if !(MIRROR_DURATION_MIN..=limit).contains(&duration) {
        return Err(invalid(&format!(
            "mirror duration must be finite in .1..{} seconds",
            limit.as_secs()
        )));
    }
    Ok(())
}

fn validate_outputs(outputs: &[OutputSpec], duration: Duration) -> Result<(), RenderError> {
    validate_common_outputs(outputs)?;
    // A group is one kind of output; a mix (never built) takes the stricter bound.
    mirror_duration(
        outputs
            .iter()
            .all(|output| matches!(output.mode, OutputMode::Background { .. })),
        duration,
    )
}

fn validate_measurement_outputs(
    outputs: &[OutputSpec],
    duration: Duration,
) -> Result<(), RenderError> {
    validate_common_outputs(outputs)?;
    if duration != Duration::from_secs(180) || outputs.iter().any(|output| output.max_fps != 60) {
        return Err(invalid(
            "measured mirror requires a 180s deadline and cap60 on every output",
        ));
    }
    Ok(())
}

fn validate_common_outputs(outputs: &[OutputSpec]) -> Result<(), RenderError> {
    if !(1..=4).contains(&outputs.len()) {
        return Err(invalid("bounded mirror needs one through four outputs"));
    }
    for (index, output) in outputs.iter().enumerate() {
        if !wlr_control::protocol::FPS_RANGE.contains(&output.max_fps) {
            return Err(invalid("mirror output FPS must be within 1..=240"));
        }
        match &output.mode {
            OutputMode::Preview { width, height } => logic::validate_size([*width, *height])?,
            OutputMode::Background { output: name } => {
                if name.trim().is_empty() {
                    return Err(invalid("background output name is empty"));
                }
                if outputs[..index].iter().any(|earlier| {
                    matches!(&earlier.mode,
                    OutputMode::Background { output } if output == name)
                }) {
                    return Err(invalid("background output names must be unique"));
                }
            }
        }
    }
    Ok(())
}

/// Whether the source pauses: on request, unless it still owes a first
/// picture: `waiting`, a bootstrap candidate's canvas is not ready yet.
fn source_should_pause(requested: bool, waiting: bool) -> bool {
    requested && !waiting
}

fn sync_source_activity(
    producer: &mut producer::GroupProducer,
    clock: &mut SourceClock,
    management: Option<&crate::manager::WorkerControl>,
    paused: bool,
    now: Instant,
) -> Result<bool, RenderError> {
    if clock.paused() == paused {
        return Ok(false);
    }
    if let Some(observed) = management.and_then(crate::manager::WorkerControl::hosted_media_time) {
        clock.hosted_elapsed(observed, paused);
    }
    producer.set_desktop_paused(paused)?;
    clock.set_paused(now, paused);
    Ok(true)
}

/// Admits a surface's capabilities on the host's adapter: render attachment,
/// FIFO and opaque alpha (`single::Adapter::sink`).
fn admit_capabilities(
    caps: wgpu::SurfaceCapabilities,
) -> Result<wgpu::SurfaceCapabilities, RenderError> {
    if !caps.usages.contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        || !caps.present_modes.contains(&wgpu::PresentMode::Fifo)
        || !caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque)
    {
        return Err(RenderError::CompatibleSurfaceUnavailable(
            "surface lacks shared adapter render/FIFO/opaque capabilities".into(),
        ));
    }
    Ok(caps)
}

fn choose_supported_format(
    supported: impl Fn(wgpu::TextureFormat) -> bool,
) -> Result<wgpu::TextureFormat, RenderError> {
    [
        wgpu::TextureFormat::Bgra8Unorm,
        wgpu::TextureFormat::Rgba8Unorm,
    ]
    .into_iter()
    .find(|format| supported(*format))
    .ok_or_else(|| {
        RenderError::CompatibleSurfaceUnavailable(
            "outputs lack a common encoded RGBA/BGRA8 UNORM format".into(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_deadline_and_cap_are_explicit_and_do_not_relax_normal_probes() {
        let view = View {
            size: [640, 480],
            max_fps: 60,
        };
        let outputs = preview_outputs(vec![view, view]);
        assert!(validate_measurement_outputs(&outputs, Duration::from_secs(180)).is_ok());
        assert!(validate_outputs(&outputs, Duration::from_secs(180)).is_err());
        assert!(validate_measurement_outputs(&outputs, Duration::from_secs(20)).is_err());
        let outputs = preview_outputs(vec![
            view,
            View {
                max_fps: 120,
                ..view
            },
        ]);
        assert!(validate_measurement_outputs(&outputs, Duration::from_secs(180)).is_err());
    }

    fn validate(views: &[View], duration: Duration) -> Result<(), RenderError> {
        validate_outputs(&preview_outputs(views.to_vec()), duration)
    }

    #[test]
    fn explicit_background_targets_keep_independent_caps_without_invented_geometry() {
        let outputs = background_outputs(vec![
            BackgroundView {
                name: "eDP-1".into(),
                max_fps: 120,
                fps_mode: wlr_platform::FpsMode::Cap,
            },
            BackgroundView {
                name: "HDMI-A-1".into(),
                max_fps: 60,
                fps_mode: wlr_platform::FpsMode::Cap,
            },
        ]);
        validate_outputs(&outputs, Duration::from_secs(20)).expect("finite explicit outputs");
        assert!(matches!(&outputs[0].mode, OutputMode::Background { output } if output == "eDP-1"));
        assert!(
            matches!(&outputs[1].mode, OutputMode::Background { output } if output == "HDMI-A-1")
        );
        assert_eq!((outputs[0].max_fps, outputs[1].max_fps), (120, 60));
    }

    #[test]
    fn one_background_output_uses_normal_admission_limits() {
        let screen = |fps| {
            background_outputs(vec![BackgroundView {
                name: "eDP-1".into(),
                max_fps: fps,
                fps_mode: wlr_platform::FpsMode::Cap,
            }])
        };
        for cap in [60, 180] {
            validate_outputs(&screen(cap), Duration::from_secs(20)).expect("one bounded output");
        }
        assert!(validate_outputs(&[], Duration::from_secs(20)).is_err());
        assert!(validate_outputs(&screen(0), Duration::from_secs(20)).is_err());
        assert!(validate_outputs(&screen(241), Duration::from_secs(20)).is_err());
        assert!(validate_outputs(&screen(60), Duration::from_secs(3601)).is_err());
        let screens = background_outputs(
            (0..5)
                .map(|index| BackgroundView {
                    name: format!("output-{index}"),
                    max_fps: 60,
                    fps_mode: wlr_platform::FpsMode::Cap,
                })
                .collect(),
        );
        assert!(validate_outputs(&screens[..4], Duration::from_secs(20)).is_ok());
        assert!(validate_outputs(&screens, Duration::from_secs(20)).is_err());
    }

    #[test]
    fn background_admission_rejects_duplicate_empty_names_caps_and_unbounded_duration() {
        let screens = |left: &str, right: &str, fps| {
            background_outputs(vec![
                BackgroundView {
                    name: left.into(),
                    max_fps: fps,
                    fps_mode: wlr_platform::FpsMode::Cap,
                },
                BackgroundView {
                    name: right.into(),
                    max_fps: 60,
                    fps_mode: wlr_platform::FpsMode::Cap,
                },
            ])
        };
        assert!(validate_outputs(&screens("eDP-1", "eDP-1", 60), Duration::from_secs(1)).is_err());
        assert!(validate_outputs(&screens("", "HDMI-A-1", 60), Duration::from_secs(1)).is_err());
        assert!(
            validate_outputs(&screens("eDP-1", "HDMI-A-1", 241), Duration::from_secs(1)).is_err()
        );
        assert!(
            validate_outputs(&screens("eDP-1", "HDMI-A-1", 60), Duration::from_secs(3601)).is_err()
        );
    }

    #[test]
    fn mirror_duration_is_bounded_by_output_mode() {
        let screens = background_outputs(vec![BackgroundView {
            name: "eDP-1".into(),
            max_fps: 60,
            fps_mode: wlr_platform::FpsMode::Cap,
        }]);
        validate_outputs(&screens, Duration::from_secs(3600)).expect("an hour on a background");
        assert!(validate_outputs(&screens, Duration::from_secs(3601)).is_err());
        let view = View {
            size: [640, 360],
            max_fps: 60,
        };
        let windows = preview_outputs(vec![view, view]);
        validate_outputs(&windows, Duration::from_secs(20)).expect("20 s in preview windows");
        assert!(validate_outputs(&windows, Duration::from_secs(21)).is_err());
        for background in [true, false] {
            mirror_duration(background, Duration::from_millis(100)).expect("the shortest run");
            assert!(mirror_duration(background, Duration::from_millis(99)).is_err());
        }
    }

    #[test]
    fn format_admission_never_substitutes_srgb_or_unsupported_adapter() {
        use wgpu::TextureFormat::{Bgra8Unorm, Bgra8UnormSrgb, Rgba8Unorm};
        let choose = |formats: &[wgpu::TextureFormat]| {
            choose_supported_format(|format| formats.contains(&format))
        };
        assert_eq!(
            choose(&[Bgra8Unorm, Rgba8Unorm]).expect("encoded format"),
            Bgra8Unorm
        );
        assert_eq!(choose(&[Rgba8Unorm]).expect("encoded format"), Rgba8Unorm);
        assert!(choose(&[Bgra8UnormSrgb]).is_err());
        assert!(choose(&[]).is_err(), "incompatible adapter has no formats");
    }

    #[test]
    fn preview_admission_is_bounded_before_any_native_work() {
        let view = View {
            size: [1920, 1080],
            max_fps: 60,
        };
        assert!(validate(&[view, view], Duration::from_secs(20)).is_ok());
        assert!(validate(&[view; 5], Duration::from_secs(1)).is_err());
        assert!(validate(&[view; 2], Duration::from_secs(21)).is_err());
        assert!(validate(&[View { max_fps: 0, ..view }, view], Duration::from_secs(1)).is_err());
    }

    #[test]
    fn desktop_pause_keeps_bootstrap_until_the_source_is_ready() {
        assert!(
            !source_should_pause(true, true),
            "unready live unpaused candidate must bootstrap"
        );
        assert!(
            source_should_pause(true, false),
            "first ready ends bootstrap exception; zero consumers or explicitly paused \
             candidates do not start ongoing work"
        );
        assert!(
            !source_should_pause(false, false),
            "an active sibling keeps the source running"
        );
    }

    #[test]
    fn pause_waits_for_every_bootstrapping_slot_canvas() {
        use canvas::{CanvasId, CanvasSet, Canvases};
        let first = CanvasId::SOLE;
        let second = first.next().expect("second canvas");
        let mut open = CanvasSet::sole();
        open.insert(second).expect("two canvases");
        let mut canvases = Canvases::new(3);
        canvases
            .sync(&open, |slot| [Some(first), Some(second), None][slot])
            .expect("open canvases");
        // Slots 0 and 1 bootstrap; slot 2 has no picture and is paused.
        let bootstrapping = [true, true, false];
        let waiting = |canvases: &Canvases| {
            bootstrapping
                .iter()
                .enumerate()
                .any(|(slot, bootstrap)| *bootstrap && !canvases.ready(slot))
        };
        assert!(!source_should_pause(true, waiting(&canvases)));
        canvases.set_ready(first, true);
        assert!(
            !source_should_pause(true, waiting(&canvases)),
            "a ready canvas does not end the bootstrap of a slot on another"
        );
        canvases.set_ready(second, true);
        assert!(
            source_should_pause(true, waiting(&canvases)),
            "every bootstrapping slot's canvas is ready"
        );
        canvases.set_ready(first, false);
        assert!(!source_should_pause(true, waiting(&canvases)));
        assert!(!source_should_pause(false, waiting(&canvases)));
    }
}
