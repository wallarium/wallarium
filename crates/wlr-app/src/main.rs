mod audio;
#[cfg(feature = "bench")]
mod bench;
#[cfg(feature = "bench")]
#[global_allocator]
static ALLOCATOR: bench::alloc::CountingAlloc = bench::alloc::CountingAlloc;
mod cache_store;
mod capture_script;
mod capture_text;
mod cleanup;
mod config;
mod config_command;
mod control_transport;
#[cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "the render node is read only by the Linux Web renderer (decision `platform/wlr-web-runtime-absent-non-linux`)"
    )
)]
mod gpu_policy;
mod image_cache;
mod inspect_json;
mod live_properties;
mod managed_audio;
mod manager;
mod manager_runtime;
mod manager_visual;
#[cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "measured runs are Linux-only (decision `platform/measured-runs-wayland-only`)"
    )
)]
mod measurement;
mod media;
mod media_snapshot;
#[cfg(target_os = "linux")]
mod media_source;
#[cfg(not(target_os = "linux"))]
#[path = "media_source_unsupported.rs"]
mod media_source;
#[cfg(test)]
#[path = "../tests/support/memory_dir.rs"]
mod memory_dir;
mod output_sink;
mod outputs;
mod pipeline_store;
mod placement;
mod playback_rate;
#[cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "Web pointer delivery is Linux-only (decision `platform/wlr-web-runtime-absent-non-linux`)"
    )
)]
mod pointer_input;
mod preparation;
mod presentation;
mod process_supervisor;
mod project_selection;
mod restart_policy;
mod scene_admission;
mod scene_audio;
mod scene_pointer;
mod scene_producer;
mod scene_script;
mod scene_script_host;
mod scene_script_live;
mod scene_sound_control;
mod scene_video;
#[expect(dead_code, reason = "the service reads the settings file next")]
mod settings_library;
mod shader_cache;
mod shader_host;
mod shared_host;
// The user service manager behind one API: systemd on Linux, Unsupported
// elsewhere (decision `platform/service-supervisor-adapter`).
mod desktop_id;
#[cfg(target_os = "linux")]
mod service_supervisor;
#[cfg(not(target_os = "linux"))]
#[path = "service_supervisor_unsupported.rs"]
mod service_supervisor;
#[allow(unsafe_code)]
mod signal_origin;
mod still;
mod termination;
mod thread_stop;
mod trusted_worker;
mod video;
mod wake;
#[cfg(target_os = "linux")]
mod web;
// No browser runtime off Linux (decision `platform/wlr-web-runtime-absent-non-linux`): the same API, refusing.
#[cfg(not(target_os = "linux"))]
#[path = "web_unsupported.rs"]
mod web;
#[cfg(target_os = "linux")]
mod web_gpu_frames;
#[cfg(target_os = "linux")]
mod web_pcm;
#[cfg(target_os = "linux")]
mod web_properties;
use anyhow::{Context, Result, bail};
use std::{path::PathBuf, time::Duration};
#[cfg(not(target_os = "linux"))]
use web as web_properties;
const HELP: &str = "wallarium — Rust/wgpu Wallpaper Engine scene player

Usage:
  wallarium inspect PROJECT [--assets DIR]
  wallarium inspect --json PROJECT [--assets DIR] [--dependency ID=ABS_ROOT] [--shader-worker PATH]
  wallarium inspect --verdict PROJECT [--assets DIR] [--dependency ID=ABS_ROOT] [--shader-worker PATH]
  wallarium capture PROJECT [--assets DIR] [--output PNG]
      [--time SECONDS] [--epoch-millis MS] [--size WIDTHxHEIGHT] [--video-color gpu|cpu]
      [--scene-decoded-mib 1..1024] [--cursor X,Y]
      [--capture-text --script-worker ELF --text-font-alias systemfont_NAME=ABSOLUTE_FONT]
  wallarium preview PROJECT [--assets DIR] [--size WIDTHxHEIGHT]
      [--duration SECONDS] [--fps FPS] [--fps-mode cap]
      [--fps-mode refresh-divisor --divisor 1..8] [--presentation-mode source|fixed]
      [--playback-rate 0.25..4]
  wallarium mirror-preview PROJECT --view WIDTHxHEIGHT@FPS --view WIDTHxHEIGHT@FPS
      [--assets DIR] [--duration SECONDS] [--presentation-mode source|fixed]
  wallarium mirror-background PROJECT --screen OUTPUT@FPS[:MODE] [--screen ...]
      (MODE cap|output; or --screen OUTPUT@refresh-divisor:N)
      [--assets DIR] [--duration SECONDS] [--presentation-mode source|fixed]
  wallarium background PROJECT --monitor OUTPUT [--assets DIR]
      [--duration SECONDS | --forever] [--fps FPS] [--fps-mode cap]
      [--fps-mode refresh-divisor --divisor 1..8] [--presentation-mode source|fixed]
      [--playback-rate 0.25..4]
  wallarium manager status|start|stop|recover|pause|resume
      [--output OUTPUT] [--state-dir ABSOLUTE_DIR]
  wallarium manager change [--config FILE] [--state-dir ABSOLUTE_DIR]
      (finds the running service itself; manager --help lists every command)
  wallarium manager serve --state-dir ABSOLUTE_DIR [--intent-dir ABSOLUTE_DIR] [--settings ABSOLUTE_FILE]
  wallarium manager watch [--pictures] [--state-dir ABSOLUTE_DIR]
  wallarium config check [FILE]

Inspect --verdict prints only the verdict JSON. Any verdict exits 0.
Parse or preparation errors exit nonzero. Inspect --shader-worker prepares
scene shaders in a trusted worker.

Config check reads a settings file (config.toml of the user when FILE is omitted)
and prints FILE:LINE:COLUMN of every problem with what to write instead. It needs no
running manager. Exits 1 when the file has errors.

Manager serve is explicit and installs no OS autostart. An accepted change is not
on screen yet; status distinguishes waiting/prepared/active and recovery-required.
Manager controls only its own workers and never adopts a saved PID.

PROJECT is a local project directory. Shared Wallpaper Engine assets may be
required. Capture defaults to frame.png, t=0 and epoch=0. Live presentation uses
the system wall clock for Date.now() and runs for 10 seconds with a 30 FPS upper cap by default.
--fps 1..240 is an upper presentation cap, never a source-rate promise.
--fps-mode (per output; MODE in --screen OUTPUT@FPS:MODE): cap (default) keeps --fps as an
exact limit on the average rate (100 on 144 Hz holds frames for one or two refreshes,
averaging 100; 72 on 144 Hz is an even two, 144 on 144.001 Hz every refresh);
refresh-divisor presents every N-th refresh with --divisor N (1..8, required; --fps is
refused): 3 on 144 Hz gives 48, 1 every refresh. While the output reports no refresh rate
(preview window), cap falls back to the --fps cap and refresh-divisor to N/60 s.
--playback-rate R (preview, background; default 1) plays the wallpaper's media clock at R
times normal speed: 0.25..4 for Scene, 0.25..2 for Video, in steps of 0.01; Web is refused.
Clocks of the page (Date, timeOfDay) and the presentation cadence stay on the wall clock.
Scene sound the CLI plays itself (--audio-volume above 0) needs rate 1; Video sound is stretched.
--presentation-mode source (default) submits new publications or required repaints;
fixed permits repeating retained content at the configured cap. Neither is scanout feedback.
Background requires an explicit output name (Wayland or X11 RandR). Bounded duration is at most
1 hour; --forever waits for the selected output to reconnect until stopped.
Mirror preview explicitly shares one Scene or Video state across 2..4 independent
windows, with an upper cap per view and a maximum duration of 20 seconds.
Mirror background shows one Scene, Video or Web source on 1..4 explicit output
names for at most 1 hour.
Only Scene and Web mirrors accept --measurement START_NS:END_NS: a CLOCK_MONOTONIC
window of 1..3600 seconds that ends within the run's --duration. Each output reports
its successful present returns (not scanout) between the first read of a ready source
at or after START_NS and the first read at or after END_NS, and per second over that span.
Supply a 64-digit lowercase --measurement-source-binding SHA256 manifest label; this
label alone does not prove the running ELF/source.
This mode does not authorize or validate a performance comparison.

Only the documented supported scene/image/effect/particle profile is accepted;
arbitrary shaders/scripts return capability errors. Video uses CPU SDR decode; audio playback requires explicit --audio-volume >0;
video capture sequentially decodes the first loop, holding last frame past EOF.
--video-color gpu|cpu (default gpu) selects where Video capture/preview/background converts
color: gpu decodes strict BT.709 limited 4:2:0 H.264 to NV12 and converts it in a shader,
with or without audio; any other stream keeps CPU RGBA. cpu always uses CPU RGBA.
Web capture/preview requires --web-helper PATH --web-runtime DIR (trusted CLI paths).
Web capture --time T (0..120) is wall-clock settle after the first authored paint
(0 = that paint), not an exact page clock; preview lasts at most 20s.
Web background requires --monitor OUTPUT; --forever waits for output reconnection until stopped.
Native Web layout uses output logical size and scale; browser isolation/resource limits remain enforced.
--web-timezone IANA overrides the trusted host timezone (UTC fallback).
--web-renderer software|hardware (default hardware) selects the browser backend only; wgpu is unchanged.
--pointer on|off (default on) allows input in independent Web and pointer-reading
Scene preview/background. Groups always pass through. Use off to disable input.
--dependency ID=ABS_ROOT explicitly allows one local preset dependency (repeatable, at most32).
--preset ABS_DIR applies an explicit preset project over PROJECT (its dependency ID binds to PROJECT).
--set NAME=VALUE sets a user property over the default and preset (repeatable; capture, preview,
background). bool: true|false; slider: number within the authored range; color: \"R G B\" in 0..1,
R,G,B or #RRGGBB; combo: option value; textinput: text. A wrong type, a value outside the range,
an unknown option or name is an error, never clamped.
Surface-local pointer input is opt-in for Web and default for Scene preview/background; it includes
left clicks on the exposed surface and requests no keyboard focus or global input.
Scene camera parallax follows the pointer only while it is over the visible wallpaper
surface; otherwise it holds the last position (center before any motion).
Scene capture --cursor X,Y holds the pointer at output pixels X,Y from t=0.
--fit cover|contain|stretch (default cover) places Scene and Video on the output;
contain adds black margins, stretch changes proportions. --position X,Y (0..1 each,
default 0.5,0.5; cover only) moves the cover crop window: 0 shows the left/top edge,
1 the right/bottom. Pointer input in a contain margin is not on the scene. Web rejects both.

Audio policy: --audio-volume 0..100 (default 0), --mute, --audio-sink NAME,
--audio-source NAME|default-monitor, --audio-group TOKEN. Inspect/capture stay silent.
Live Video, Web and authored scene sound objects support audio. Web and authored scene audio effects can analyze an explicit output MONITOR;
default-monitor follows the default output sink, never the microphone. Mute preserves analysis.
A wallpaper that reads no spectrum ignores --audio-source and opens no capture.
One native playback owns each group; waiting clients retry ownership without rewinding visuals.
Scene CPU preparation can use --shader-worker ABSOLUTE_TRUSTED_EXECUTABLE; SceneScript requires --script-worker ABSOLUTE_TRUSTED_EXECUTABLE. No PATH or project-controlled worker selection.
Live Video (preview, background, mirror) decodes eligible streams with VA-API only through
--video-hwdec ABSOLUTE_TRUSTED_EXECUTABLE (the installation's wlr-video-hwdec); without it,
or when it is refused, Video decodes on the CPU (journal: video-decode path=cpu reason=no-helper).

  -h, --help   Show this help without opening a project or GPU";

/// Drops the analysis source of a wallpaper that reads no spectrum and tells
/// the manager (status `not-needed`); the wallpaper starts without capture.
fn analysis_not_needed(
    audio: &mut audio::AudioOptions,
    management: Option<&manager::WorkerControl>,
    what: &str,
) {
    println!("sound analysis not needed: {what} reads no sound spectrum; no capture");
    audio.source = None;
    audio::AnalysisReporter::new(management).report(audio::AnalysisReport::NotNeeded);
}

/// System font roots for `systemfont_<name>` substitutes; user font
/// directories are deliberately not searched.
fn system_font_roots() -> Vec<PathBuf> {
    system_font_roots_for(std::env::consts::OS)
}

/// The per-OS table behind [`system_font_roots`], a pure function of the OS
/// name so every row is tested on any host (decision `platform/system-font-roots-macos`):
/// Linux — the distribution and local font trees; macOS — the system fonts
/// (`Supplemental` with Arial, Times New Roman, Courier New… is beneath
/// `/System/Library/Fonts`, the scan descends into it) and the fonts an
/// administrator installed for all users; elsewhere none, so a `systemfont_`
/// text font is Unsupported.
fn system_font_roots_for(os: &str) -> Vec<PathBuf> {
    let roots: &[&str] = match os {
        "linux" => &["/usr/share/fonts", "/usr/local/share/fonts"],
        "macos" => &["/System/Library/Fonts", "/Library/Fonts"],
        _ => &[],
    };
    roots.iter().map(PathBuf::from).collect()
}

fn main() -> Result<()> {
    wlr_content::load_trace::start();
    // Before any scene loads, in every subcommand (scene-loading workers included).
    wlr_content::set_system_font_roots(system_font_roots())
        .expect("system font roots are set once, first thing in main");
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_some_and(|command| command == "manager") {
        args.next();
        return manager_runtime::cli(args);
    }
    if args.peek().is_some_and(|command| command == "config") {
        args.next();
        return config_command::cli(args);
    }
    if args.peek().is_some_and(|command| command == "inspect") {
        let inspect: Vec<String> = args.collect();
        if inspect
            .iter()
            .any(|arg| matches!(arg.as_str(), "--json" | "--verdict"))
        {
            return inspect_json::cli(&inspect[1..]);
        }
        return run_wallpaper(inspect.into_iter(), None);
    }
    #[cfg(feature = "bench")]
    if args.peek().is_some_and(|command| command == "bench") {
        args.next();
        return bench::cli(args);
    }
    run_wallpaper(args, None)
}

fn run_wallpaper(
    args: impl Iterator<Item = String>,
    management: Option<manager::WorkerControl>,
) -> Result<()> {
    run_wallpaper_group(args, management, None, None)
}
fn run_wallpaper_group(
    mut args: impl Iterator<Item = String>,
    management: Option<manager::WorkerControl>,
    shared: Option<std::sync::Arc<manager_runtime::group_runtime::Control>>,
    resolved_group: Option<wlr_content::ResolvedProject>,
) -> Result<()> {
    let command = args.next().context(HELP)?;
    if command == "--help" || command == "-h" {
        println!("{HELP}");
        return Ok(());
    }
    if ![
        "inspect",
        "capture",
        "preview",
        "background",
        "mirror-preview",
        "mirror-background",
    ]
    .contains(&command.as_str())
    {
        bail!("unknown command {command:?}\n\n{HELP}");
    }
    let is_mirror = matches!(command.as_str(), "mirror-preview" | "mirror-background");
    let project = args
        .next()
        .context("project directory is required; use --help for usage")?;
    if project == "--help" || project == "-h" {
        println!("{HELP}");
        return Ok(());
    }
    let project = PathBuf::from(project);
    let mut capture_text_snapshot = false;
    let mut text_font_aliases = wlr_content::SceneFontAliases::new();
    let mut assets = None;
    let mut dependencies = std::collections::BTreeMap::new();
    let mut property_args = project_selection::PropertyArguments::default();
    let mut output = PathBuf::from("frame.png");
    let mut time = 0.0_f64;
    let mut epoch = 0;
    let mut size = None;
    let mut mirror_views = Vec::new();
    let mut mirror_screens = Vec::new();
    let mut duration = 10.0_f64;
    let mut duration_explicit = false;
    let mut measurement_window = None;
    let mut measurement_source_binding = None;
    let mut forever = false;
    let mut fps = 30;
    let mut fps_explicit = false;
    let mut fps_mode_name = None;
    let mut divisor = None;
    let mut fps_mode = wlr_platform::FpsMode::Cap;
    let mut presentation_mode = presentation::Mode::Source;
    let mut monitor = None;
    let mut web_helper = None;
    let mut web_runtime = None;
    let mut web_timezone = None;
    let mut web_renderer = config::WebRendererPolicy::default();
    let mut scene_cpu_budget = wlr_content::SceneCpuBudget::default();
    let mut shader_worker = None;
    let mut shader_worker_identity: Option<shader_cache::WorkerIdentity> = None;
    let mut script_worker = None;
    let mut video_hwdec = None;
    let mut pointer_enabled = wlr_control::protocol::Assignment::DEFAULT_POINTER;
    let mut capture_cursor = None;
    let mut audio = audio::AudioOptions::default();
    let mut video_color = video::VideoColor::default();
    let mut fit = None;
    let mut position = None;
    let mut playback_rate = wlr_control::protocol::PlaybackRate::NORMAL;
    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            println!("{HELP}");
            return Ok(());
        }
        if arg == "--capture-text" {
            anyhow::ensure!(command == "capture", "--capture-text is capture-only");
            capture_text_snapshot = true;
            continue;
        }
        if arg == "--mute" {
            audio.mute = true;
            continue;
        }
        if arg == "--forever" {
            if command != "background" {
                bail!("--forever is available only for background");
            }
            forever = true;
            continue;
        }
        let value = args
            .next()
            .with_context(|| format!("missing value after {arg}"))?;
        if property_args.argument(&command, &arg, &value)? {
            continue;
        }
        match arg.as_str() {
            "--measurement" => {
                anyhow::ensure!(is_mirror, "--measurement is only valid for mirror commands");
                measurement_window = Some(parse_measurement_window(&value)?);
            }
            "--measurement-source-binding" => {
                measurement_source_binding = Some(value);
            }
            "--view" => {
                anyhow::ensure!(
                    command == "mirror-preview",
                    "--view is only valid for mirror-preview"
                );
                anyhow::ensure!(
                    mirror_views.len() < 4,
                    "mirror-preview accepts at most 4 views"
                );
                mirror_views.push(parse_mirror_view(&value)?);
            }
            "--screen" => {
                anyhow::ensure!(
                    command == "mirror-background",
                    "--screen is only valid for mirror-background"
                );
                anyhow::ensure!(
                    mirror_screens.len() < 4,
                    "mirror-background accepts at most 4 screens"
                );
                mirror_screens.push(parse_mirror_screen(&value)?);
            }
            "--duration" => {
                duration = value.parse()?;
                duration_explicit = true;
            }
            "--fps" => {
                anyhow::ensure!(
                    !is_mirror,
                    "mirror commands specify FPS in each --view or --screen"
                );
                fps = value.parse()?;
                fps_explicit = true;
            }
            "--fps-mode" => {
                anyhow::ensure!(
                    !is_mirror,
                    "mirror-background sets the FPS mode in each --screen OUTPUT@FPS:MODE"
                );
                fps_mode_name = Some(value);
            }
            "--divisor" => {
                anyhow::ensure!(
                    !is_mirror,
                    "mirror-background sets the divisor in each --screen OUTPUT@refresh-divisor:N"
                );
                divisor = Some(value.parse::<u64>().context("--divisor must be 1..8")?);
            }
            "--presentation-mode" => {
                presentation_mode = presentation::Mode::parse(&value).map_err(anyhow::Error::msg)?
            }
            "--audio-volume" => audio.set_volume(&value)?,
            "--audio-sink" => audio.sink = Some(value),
            "--audio-source" => audio.source = Some(value),
            "--audio-group" => audio.group = Some(value),
            "--fit" => {
                fit = Some(wlr_render::Fit::parse(&value).with_context(|| {
                    format!("--fit must be cover|contain|stretch, got {value:?}")
                })?);
            }
            "--position" => position = Some(parse_position(&value)?),
            "--monitor" => monitor = Some(value),
            "--assets" => assets = Some(PathBuf::from(value)),
            "--text-font-alias" => {
                anyhow::ensure!(command == "capture", "--text-font-alias is capture-only");
                capture_text::alias(&mut text_font_aliases, &value)?;
            }
            "--dependency" => project_selection::argument(&mut dependencies, &value)?,
            "--web-helper" => web_helper = Some(PathBuf::from(value)),
            "--web-runtime" => web_runtime = Some(PathBuf::from(value)),
            "--web-timezone" => web_timezone = Some(value),
            "--web-renderer" => web_renderer = config::WebRendererPolicy::parse(&value)?,
            "--video-color" => {
                anyhow::ensure!(
                    video::VideoColor::applies_to(&command),
                    "--video-color is only valid for capture, preview, background and mirror commands"
                );
                video_color = video::VideoColor::parse(&value)?;
            }
            "--playback-rate" => {
                anyhow::ensure!(
                    matches!(command.as_str(), "preview" | "background"),
                    "--playback-rate is only valid for preview and background \
                     (capture --time is already media time; mirror commands play at normal speed)"
                );
                playback_rate = value
                    .parse()
                    .map_err(|error| anyhow::anyhow!("--playback-rate {value:?}: {error}"))?;
            }
            "--scene-decoded-mib" => {
                scene_cpu_budget = shader_host::capture_budget(&command, &value)?;
            }
            "--shader-worker" => shader_worker = Some(PathBuf::from(value)),
            // The manager's hash of the installed worker: the engine of the scene disk cache.
            "--shader-worker-identity" => {
                shader_worker_identity = Some(value.parse().map_err(anyhow::Error::msg)?);
            }
            "--script-worker" => script_worker = Some(PathBuf::from(value)),
            "--video-hwdec" => {
                // Capture and inspection decode on the CPU (exact frames).
                anyhow::ensure!(
                    matches!(
                        command.as_str(),
                        "preview" | "background" | "mirror-preview" | "mirror-background"
                    ),
                    "--video-hwdec is only valid for preview, background and mirror commands"
                );
                video_hwdec = Some(PathBuf::from(value));
            }
            "--pointer" => {
                pointer_enabled = match value.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => bail!("--pointer expects on or off"),
                };
            }
            "--cursor" => {
                anyhow::ensure!(command == "capture", "--cursor is capture-only");
                capture_cursor = Some(parse_cursor(&value)?);
            }
            "--output" => output = PathBuf::from(value),
            "--time" => time = value.parse()?,
            "--epoch-millis" => epoch = value.parse()?,
            "--size" => {
                let (w, h) = value.split_once('x').context("size must be WIDTHxHEIGHT")?;
                size = Some([w.parse()?, h.parse()?]);
            }
            _ => bail!("unknown argument {arg}"),
        }
    }
    anyhow::ensure!(
        capture_text_snapshot || text_font_aliases.is_empty(),
        "--text-font-alias requires --capture-text"
    );
    let measurement_request = match (measurement_window, measurement_source_binding) {
        (None, None) => None,
        (None, Some(_)) => bail!("--measurement-source-binding requires --measurement"),
        (Some(_), None) => bail!("--measurement requires --measurement-source-binding SHA256"),
        (Some(window), Some(binding)) => {
            anyhow::ensure!(
                binding.len() == 64
                    && binding
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
                "measurement source binding must be 64 lowercase hex digits"
            );
            Some((binding, window))
        }
    };
    let mirror_measurement =
        measurement_request
            .as_ref()
            .map(|(binding, window)| shared_host::Measurement {
                binding,
                window: *window,
            });
    if forever && duration_explicit {
        bail!("--forever and --duration cannot be combined");
    }
    if is_mirror {
        anyhow::ensure!(
            size.is_none() && monitor.is_none(),
            "mirror commands use --view or --screen for their outputs"
        );
        shared_host::mirror_duration(
            command == "mirror-background",
            Duration::try_from_secs_f64(duration)
                .map_err(|_| anyhow::anyhow!("mirror duration must be finite"))?,
        )?;
        anyhow::ensure!(
            management.is_none(),
            "mirror commands are unmanaged and bounded"
        );
        fps = if command == "mirror-background" {
            validate_mirror_screens(&mirror_screens)?
        } else {
            anyhow::ensure!(
                (2..=4).contains(&mirror_views.len()),
                "mirror-preview requires 2..4 --view WIDTHxHEIGHT@FPS arguments"
            );
            mirror_views
                .iter()
                .map(|view| view.max_fps)
                .max()
                .expect("mirror views validated nonempty")
        };
    }
    if !time.is_finite() || !(0.0..=86_400.0).contains(&time) {
        bail!("time must be finite in 0..86400 seconds");
    }
    if !is_mirror {
        fps_mode = cli_fps_mode(fps_mode_name.as_deref(), divisor, fps_explicit)?;
        if let Some(divisor) = fps_mode.divisor() {
            fps = divisor.producer_fps();
        }
    }
    anyhow::ensure!(
        wlr_control::protocol::FPS_RANGE.contains(&fps),
        "--fps upper cap must be in 1..{}",
        wlr_control::protocol::MAX_FPS
    );
    audio.validate()?;
    let placement = wlr_render::Placement::new(
        fit.unwrap_or_default(),
        position.unwrap_or(wlr_render::Placement::CENTER),
    )
    .map_err(|error| anyhow::anyhow!("--fit/--position: {error}"))?;
    audio::report_backend(&command);
    if let Some(worker) = &script_worker {
        anyhow::ensure!(worker.is_absolute(), "--script-worker must be absolute");
    }
    let selected_project = project;
    let resolved = match resolved_group {
        Some(resolved) => resolved,
        None => property_args.resolve(&selected_project, &dependencies)?,
    };
    let project = resolved.base_root();
    let metadata = resolved.project();
    anyhow::ensure!(
        !capture_text_snapshot || metadata.kind() == wlr_content::ProjectKind::Scene,
        "--capture-text requires a Scene project"
    );
    if let Some(control) = &management {
        control.validate_project_kind(metadata.kind())?;
    }
    anyhow::ensure!(
        command != "mirror-preview" || metadata.kind() != wlr_content::ProjectKind::Web,
        "mirror-preview requires a Scene or Video project"
    );
    anyhow::ensure!(
        mirror_measurement.is_none()
            || matches!(
                metadata.kind(),
                wlr_content::ProjectKind::Scene | wlr_content::ProjectKind::Web
            ),
        "--measurement is defined for Scene and Web mirrors"
    );
    let pointer_use = if !pointer_enabled || !matches!(command.as_str(), "preview" | "background") {
        pointer_input::PointerUse::Ignores
    } else if shared.is_some() {
        // A grouped Scene cannot take the pointer whatever it reads, so it is
        // not analysed: the unknown use is the exclusive one.
        pointer_input::PointerUse::of_kind(metadata.kind())
            .unwrap_or(pointer_input::PointerUse::Exclusive)
    } else {
        pointer_input::pointer_use_or_assume(
            pointer_input::content_pointer_use(&resolved, assets.as_deref()),
            |error| {
                eprintln!("pointer analysis failed, keeping pointer input: {error:#}");
            },
        )
    };
    let pointer_policy =
        pointer_input::worker_policy(pointer_enabled, &command, pointer_use, shared.is_some());
    anyhow::ensure!(
        capture_cursor.is_none() || metadata.kind() == wlr_content::ProjectKind::Scene,
        "--cursor requires a Scene project"
    );
    anyhow::ensure!(
        shader_worker_identity.is_none() || shader_worker.is_some(),
        "--shader-worker-identity requires --shader-worker"
    );
    if shader_worker.is_some() && metadata.kind() != wlr_content::ProjectKind::Scene {
        bail!("--shader-worker is only valid for scene projects");
    }
    if script_worker.is_some() && metadata.kind() != wlr_content::ProjectKind::Scene {
        bail!("--script-worker is only valid for scene projects");
    }
    if let Some(helper) = &video_hwdec {
        anyhow::ensure!(
            metadata.kind() == wlr_content::ProjectKind::Video,
            "--video-hwdec is only valid for video projects"
        );
        video::use_hwdec_helper(helper);
    }
    let mut worker_stop = wlr_platform::StopToken::default();
    let worker_signals = if shader_worker.is_some() || script_worker.is_some() {
        if let Some(control) = &management {
            worker_stop = control.stop_token();
            None
        } else {
            Some(termination::install(&mut worker_stop)?)
        }
    } else {
        None
    };
    // Immutable group policy lives outside factories; presenters acquire only when
    // actual native playback is ready and retire before releasing their own lease.
    // Under the manager the wallpaper's mute is a live setting: the playback
    // opens at the wallpaper's volume and stays silent until unmuted
    // (decision `audio/sound-belongs-to-wallpaper`).
    if let Some(control) = &management {
        control.init_wallpaper_sound(audio.volume, std::mem::take(&mut audio.mute));
    }
    let effective_volume = audio.effective_volume(&command);
    // Scene sound the process plays itself (`SceneSounds`) follows its own
    // decoders, not the picture's clock: only hosted sound (the manager's
    // actor) and Video sound are stretched.
    let in_process_sound = in_process_wallpaper_sound(
        metadata.kind(),
        effective_volume,
        management.is_some(),
        management
            .as_ref()
            .is_some_and(manager::WorkerControl::controller_audio),
    );
    let local_scene_sound = metadata.kind() == wlr_content::ProjectKind::Scene && in_process_sound;
    check_playback_rate(playback_rate, metadata.kind(), local_scene_sound)?;
    let video_output = if video::gpu_color_mode(
        video_color,
        &command,
        metadata.kind() == wlr_content::ProjectKind::Video,
    ) {
        wlr_video::VideoOutput::Yuv420 { p010: true }
    } else {
        wlr_video::VideoOutput::RgbaSrgb
    };

    // A source without a spectrum reader is not an error (decision `audio/analysis-enabled-by-default`): an
    // extra setting must never stop a wallpaper. No capture is opened.
    if audio.analysis_source(&command).is_some()
        && !matches!(
            metadata.kind(),
            wlr_content::ProjectKind::Web | wlr_content::ProjectKind::Scene
        )
    {
        analysis_not_needed(&mut audio, management.as_ref(), "this wallpaper type");
    }

    if metadata.kind() == wlr_content::ProjectKind::Web {
        anyhow::ensure!(
            placement == wlr_render::Placement::default(),
            "unsupported capability: --fit/--position for Web (pages lay themselves out)"
        );
        if let Some(e) = metadata.unity_webgl() {
            eprintln!(
                "Unity WebGL build ({e}): heavy page, needs hardware WebGL2; first scene frames may take tens of seconds."
            );
        }
        if command == "inspect" {
            println!(
                "web metadata; bounded CEF capture/preview requires explicit trusted helper/runtime and enforced resource isolation"
            );
            return Ok(());
        }
        web::validate_request(
            &command,
            time,
            duration,
            forever,
            web_helper.as_deref(),
            web_runtime.as_deref(),
            monitor.as_deref(),
        )?;
        let requested_size = size.unwrap_or([640, 360]);
        let fitted_viewport = web::viewport(requested_size)?;
        let timezone = web_timezone.unwrap_or_else(web::default_timezone);
        let policy = web::WebAudioPolicy::new(&audio, &command, effective_volume);
        let web_group = (effective_volume > 0)
            .then(|| audio::GroupPolicy::new(project, audio.group.as_deref()))
            .transpose()?
            .map(|group| match &management {
                Some(control) => group.held(control.audio_permission()),
                None => group,
            });
        let config = web::CefConfig::new(
            web_helper.as_deref().context("web helper required")?,
            web_runtime.as_deref().context("web runtime required")?,
        )?
        .with_lifetime(web::lifetime(
            &command,
            if command == "capture" {
                web::capture_settle(time)?
            } else {
                Duration::ZERO
            },
        ))?
        .with_timezone(&timezone)?;
        let config = match management
            .as_ref()
            .and_then(|control| control.containment().web())
        {
            Some(manager::containment::WebContainment::Beneath(parent)) => {
                config.with_contained_service_beneath(parent)?
            }
            Some(manager::containment::WebContainment::Service) => config.with_contained_service(),
            None => config,
        };
        let config = match web_renderer {
            config::WebRendererPolicy::Hardware => web::hardware_or_software(config)?,
            config::WebRendererPolicy::Software => config,
        };
        println!(
            "web presentation mode={} renderer={} upper_cap={fps}; configured producer cap={fps}; observed rate not measured",
            presentation_mode.name(),
            if config.hardware_webgl().is_some() {
                "hardware"
            } else {
                "software"
            }
        );
        let config = web_properties::configure(policy.configure(config), &resolved)?;
        let web_frame_path = web::WebFramePath::default();
        if command == "capture" {
            // A presented page paints at the fastest cap of its outputs,
            // set where the Shared host launches the browser.
            let config = config.with_frame_rate(fps)?;
            web::report_viewport(requested_size, fitted_viewport);
            let viewport = wlr_web::CefViewport::new(
                [fitted_viewport.width(), fitted_viewport.height()],
                120,
            )?;
            let assets = web::WebAssets::open(project, metadata.file())?;
            let (mut playback, page) =
                web::WebPlayback::launch_presented(&config, &web_frame_path, assets, viewport)?;
            let result = (|| -> Result<()> {
                let gpu = std::sync::Arc::new(gpu_policy::process()?.open()?);
                playback.bind_gpu(&gpu);
                let mut renderer =
                    wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
                let paint = playback.settled_frame(web::capture_settle(time)?)?;
                let uploaded = shared_host::upload_web_paint(
                    &mut renderer,
                    &gpu,
                    &playback,
                    &page,
                    &paint,
                    None,
                );
                let recycled = playback.recycle_paint(paint);
                uploaded?;
                recycled?;
                let pixels = renderer.capture(&gpu, requested_size)?;
                save_png(&output, &pixels, requested_size)?;
                println!(
                    "captured web paint {time}s after the first complete authored paint to {}",
                    output.display()
                );
                Ok(())
            })();
            let cleanup = playback.stop();
            return web::finish(result, cleanup);
        }
        let mut web_stop = wlr_platform::StopToken::default();
        let _termination = if let Some(control) = &management {
            web_stop = control.stop_token();
            None
        } else {
            Some(termination::install(&mut web_stop)?)
        };
        // The completion export describes the run of one independent output.
        let diagnostic_export = shared.is_none()
            && !is_mirror
            && std::env::var_os("WLR_WEB_TRACE").is_some_and(|value| value != "0");
        let (completed, completions) = std::sync::mpsc::sync_channel(1);
        let diagnostic_lost = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let start = shared_host::GroupStart::Web(Box::new(shared_host::WebStart {
            config,
            frame_path: web_frame_path,
            project,
            entry: metadata.file(),
            group: web_group.as_ref().map(audio::GroupPolicy::client),
            policy,
            completion: diagnostic_export.then(|| {
                shared_host::WebCompletion::new(completed, std::sync::Arc::clone(&diagnostic_lost))
            }),
            management: management.as_ref(),
            stop: &web_stop,
        }));
        let properties = live_properties::LiveProperties::new(resolved.properties().clone(), None);
        // One browser for every output of a Web group, a view per distinct
        // output viewport (decision `shared/web-groups`).
        if let Some(shared) = shared {
            let control = management
                .as_ref()
                .context("managed group source authority missing")?;
            control.shared_profile_prepared()?;
            let result = shared_host::run_managed(
                start,
                shared_host::single::EarlyGpu::inline(pipeline_store::open_user),
                shared.views(),
                presentation_mode,
                shared_host::Managed {
                    control: std::sync::Arc::clone(&shared),
                    properties,
                    rate: wlr_control::protocol::PlaybackRate::NORMAL,
                    pointer_policy,
                },
            );
            return web::finish(result, control.native_retired(shared.cleanup_confirmed()));
        }
        // An unmanaged Shared source on named outputs, the same browser and
        // views as a group's (decision `web/shared-cost-stand-mirror-background`).
        if is_mirror {
            shared_host::run_background(
                start,
                shared_host::single::EarlyGpu::inline(pipeline_store::open_user),
                mirror_screens,
                Duration::from_secs_f64(duration),
                presentation_mode,
                mirror_measurement,
            )?;
            println!("{command} completed");
            return Ok(());
        }
        let options = web::run_options(&command, requested_size, duration, forever, monitor, fps)?;
        if let Some(control) = &management {
            control.waiting("metadata and web config validated")?;
        }
        let mut measurement = measurement::Run::from_env(options.max_fps);
        let report = shared_host::single::run_single(
            start,
            options.mode,
            shared_host::single::EarlyGpu::inline(pipeline_store::open_user),
            shared_host::single::Options {
                duration: options.duration,
                member: shared_host::single::MemberOptions {
                    pointer_policy,
                    fps_mode,
                    max_fps: options.max_fps,
                },
                mode: presentation_mode,
                properties: Some(properties),
                rate: wlr_control::protocol::PlaybackRate::NORMAL,
            },
            &mut measurement,
        );
        // The run has returned: its surfaces and the browser have retired.
        // No serialization or diagnostic write occurs in native health/present.
        let measurement_packet = measurement.finish();
        let exported = if diagnostic_export {
            let packets: Vec<_> = completions
                .try_iter()
                .map(web::WebRetiredPacket::into_json)
                .collect();
            let lost = diagnostic_lost.load(std::sync::atomic::Ordering::Acquire);
            let value = serde_json::json!({"schema":1,"event":"web-completion",
                    "status":"UNVERIFIED_DIAGNOSTICS_REQUIRE_EXTERNAL_BINDING_AND_VALID_ENDPOINTS",
                    "outer_run_ok":report.is_ok(),"packet_count":packets.len(),"handoff_losses":lost,
                    "completion_handoff_complete":packets.len()==1 && lost==0 && report.is_ok(),
                    "sample_start_boundary":"source preparation after policy attach",
                    "packets":packets,"native_measurement":measurement_packet});
            measurement::emit(value)
        } else {
            if let Some(packet) = measurement_packet
                && let Err(error) = measurement::emit(packet)
            {
                eprintln!("measurement export unavailable: {error:#}");
            }
            Ok(())
        };
        let report = web::finish(report, exported)?;
        println!(
            "web presentation ended: {:?}; {} frames in {:.3}s",
            report.reason,
            report.frames_presented,
            report.elapsed.as_secs_f64()
        );
        return Ok(());
    }
    // A display command opens its GPU while the content loads; the display
    // takes it, and leaving earlier waits for it. The Shared group root is
    // `background` too.
    let display_gpu = if matches!(
        command.as_str(),
        "preview" | "background" | "mirror-preview" | "mirror-background"
    ) {
        shared_host::single::EarlyGpu::start(pipeline_store::open_user)
    } else {
        shared_host::single::EarlyGpu::inline(pipeline_store::open_user)
    };
    // The disk caches of shader worker answers and decoded images: this process
    // owns them and their writer threads for its whole life. Only a wallpaper the
    // service shows uses them: the manager then states the identity of the
    // installed worker, which the answers need. Inspection writes none.
    let cache_identity = shader_worker_identity.filter(|_| command != "inspect");
    let image_cache = cache_identity
        .as_ref()
        .and_then(|_| image_cache::ImageCache::open_user())
        .map(std::sync::Arc::new);
    let shader_cache = cache_identity.and_then(shader_cache::Disk::open_user);
    let scene_shader_worker = shader_worker
        .as_deref()
        .map(|path| shader_host::ShaderWorker {
            path,
            cache: shader_cache.as_ref(),
        });
    let mut live_scripts = None;
    // Image of each scene object, for user-property changes in place (live only).
    let mut object_images = Vec::new();
    let mut scene = if metadata.kind() == wlr_content::ProjectKind::Scene {
        wlr_content::load_trace::mark("scene-load-begin");
        let keep_images = wlr_content::keep_decoded_images(
            image_cache
                .clone()
                .map(|images| images as std::sync::Arc<dyn wlr_content::DecodedImages>),
        );
        let scene = if capture_text_snapshot {
            capture_text::load(
                &resolved,
                assets.as_deref(),
                script_worker.as_deref(),
                epoch,
                &text_font_aliases,
                scene_cpu_budget,
                scene_shader_worker,
                &worker_stop,
            )?
        } else if command == "inspect" {
            let Some(admitted) = scene_admission::load(
                &resolved,
                assets.as_deref(),
                shader_worker.as_deref(),
                &worker_stop,
            )?
            else {
                return Ok(());
            };
            if let Some(programs) = admitted.scene_script_programs {
                println!(
                    "{programs} SceneScript programs for the whole-scene runtime; inspection does not execute JS"
                );
            }
            admitted.scene
        } else if let Some(scene) = {
            // Capture and live playback share one SceneScript path: a
            // persistent worker whose per-tick state drives renderer layers.
            let clock = if command == "capture" {
                scene_script_live::Clock::Fixed(epoch)
            } else {
                scene_script_live::Clock::Wall
            };
            match scene_script_live::load(
                &resolved,
                assets.as_deref(),
                script_worker.as_deref(),
                clock,
                fps,
                scene_cpu_budget,
                scene_shader_worker,
                &worker_stop,
                management.as_ref(),
            )? {
                None => return Ok(()),
                Some(None) => None,
                Some(Some((scene, mut live))) => {
                    // The output actor plays script-controlled sound (decision `audio/control-via-renderer-clock-socket`).
                    if let Some(control) = management
                        .as_ref()
                        .filter(|control| control.controller_audio())
                    {
                        live.attach_sound(Box::new(
                            managed_audio::sound_ipc::ManagedSoundControl::new(control.clone()),
                        ));
                    }
                    live_scripts = Some(live);
                    Some(scene)
                }
            }
        } {
            scene
        } else if let Some(worker) = scene_shader_worker {
            let prepared = if command == "capture" {
                shader_host::load_scene_with_budget(
                    &resolved,
                    assets.as_deref(),
                    worker,
                    &worker_stop,
                    management.as_ref(),
                    scene_cpu_budget,
                )?
            } else {
                shader_host::load_scene_indexed(
                    &resolved,
                    assets.as_deref(),
                    worker,
                    &worker_stop,
                    management.as_ref(),
                    &mut object_images,
                )?
            };
            let Some(scene) = prepared else {
                return Ok(());
            };
            scene
        } else {
            if command == "capture" {
                wlr_content::load_scene_from_resolved_with_budget(
                    &resolved,
                    assets.as_deref(),
                    scene_cpu_budget,
                    None,
                )
            } else {
                wlr_content::load_scene_from_resolved_indexed(
                    &resolved,
                    assets.as_deref(),
                    wlr_content::SceneCpuBudget::default(),
                    None,
                    &mut object_images,
                )
            }
            .context("loading wallpaper scene")?
        };
        drop(keep_images);
        wlr_content::load_trace::mark("scene-load-end");
        // Only the live script host writes a script-driven constant; any other
        // path would freeze it silently at its authored value (decision `scenescript/constant-script-scene-program`).
        if live_scripts.is_none()
            && command != "inspect"
            && let Some(constant) = scene.script_constant()
        {
            bail!(
                "unsupported capability: constant_script {:?} without a live SceneScript program",
                constant.key
            );
        }
        // Only standalone playback reports deferred audio. Managed Scene sound belongs
        // to the manager (decision `audio/manager-sound-handover`). Capture and inspect
        // are silent by design.
        if live_scripts.is_none()
            && management.is_none()
            && !matches!(command.as_str(), "capture" | "inspect")
        {
            scene_sound_control::report_unplayed_without_scripts(&resolved, assets.as_deref());
        }
        // Live scripts read the spectrum only through engine.registerAudioBuffers.
        if audio.analysis_source(&command).is_some()
            && !scene_audio::has_consumer(&scene)
            && !live_scripts
                .as_ref()
                .is_some_and(scene_script_live::LiveScripts::reads_audio)
        {
            analysis_not_needed(&mut audio, management.as_ref(), "this scene");
        }
        println!(
            "scene {}x{}, {} images, {} particle systems",
            scene.width,
            scene.height,
            scene.images.len(),
            scene.particles.len()
        );
        if command == "inspect" {
            println!(
                "{} animated scene properties",
                scene.property_animation_count()
            );
        }
        if command != "inspect" && !scene.property_modules.is_empty() && script_worker.is_none() {
            bail!(
                "scene property modules require an explicit --script-worker; inspection does not execute scripts"
            );
        }
        if command == "inspect" && !scene.property_modules.is_empty() {
            println!(
                "{} pending SceneScript property modules; inspection does not execute JS",
                scene.property_modules.len()
            );
        }
        Some(scene)
    } else {
        None
    };
    if command == "inspect" {
        if metadata.kind() == wlr_content::ProjectKind::Video {
            let mut video = video::VideoPlayback::new(wlr_content::open_project_file(
                project,
                metadata.file(),
            )?)?;
            println!(
                "video {:?}; CPU SDR decode, hardware decode unsupported; inspection opens no audio device",
                video.info()
            );
            video.stop()?;
        }
        return Ok(());
    }
    let mut script_factory = scene
        .as_ref()
        .map(|_| {
            scene_script_host::Factory::new(
                script_worker.as_deref(),
                fps,
                (command == "capture").then_some(epoch),
            )
        })
        .transpose()?;
    if let Some(live) = live_scripts {
        script_factory
            .as_mut()
            .context("live SceneScript requires a scene factory")?
            .set_live(live);
    }
    if let Some(shared) = shared {
        // The group's one source runs the scene's live scripts: one script
        // worker for every member (decision `shared/live-scenescript-in-shared`).
        let live_scripts = script_factory
            .as_ref()
            .is_some_and(scene_script_host::Factory::has_live);
        anyhow::ensure!(
            command == "background"
                && forever
                && pointer_policy == wlr_platform::PointerPolicy::Passthrough,
            "managed group requires explicit background/passthrough"
        );
        let control = management
            .as_ref()
            .context("managed group source authority missing")?;
        let stop = control.stop_token();
        let mut prepared = None;
        // One sound for the group: the manager hosts Scene audio; a Video
        // group plays its own stream, held until the manager permits audio
        // (the same lease as an independent managed Video).
        let video_sound = if metadata.kind() == wlr_content::ProjectKind::Video
            && effective_volume > 0
            && !control.controller_audio()
        {
            Some(
                audio::GroupPolicy::new(project, audio.group.as_deref())?
                    .held(control.audio_permission()),
            )
        } else {
            None
        };
        // The group source applies user property changes as an independent
        // worker does: same snapshot, same in-place scene targets.
        let properties = live_properties::LiveProperties::new(
            resolved.properties().clone(),
            scene.as_ref().and_then(|scene| {
                scene_property_bindings(&resolved, assets.as_deref()).map(|bindings| {
                    live_properties::SceneTargets::new(bindings, object_images.clone(), scene)
                })
            }),
        );
        let start = if metadata.kind() == wlr_content::ProjectKind::Video {
            let input = wlr_content::open_project_file(project, metadata.file())?;
            control.shared_profile_prepared()?;
            shared_host::GroupStart::Video(shared_host::VideoStart {
                input,
                output: video_output,
                sound: video_sound.as_ref().map(|group| {
                    (
                        wlr_audio::PlaybackOptions {
                            sink: audio.sink.clone(),
                            volume: f32::from(effective_volume) / 100.,
                            muted: false,
                        },
                        group.client(),
                    )
                }),
                management: Some(control),
                stop: &stop,
                placement,
            })
        } else {
            let source = prepared.insert(manager_runtime::group_runtime::PreparedSource::new(
                scene
                    .take()
                    .context("managed group requires actual prepared Scene")?,
                live_scripts,
            )?);
            control.shared_profile_prepared()?;
            shared_host::GroupStart::Scene(scene_producer::Start {
                scene: source.scene(),
                scripts: script_factory
                    .as_mut()
                    .context("managed group script factory missing")?,
                management: Some(control),
                stop: &stop,
                monitor: audio.analysis_source(&command),
                sound: None,
                placement,
                images: image_cache.clone(),
            })
        };
        let result = shared_host::run_managed(
            start,
            display_gpu,
            shared.views(),
            presentation_mode,
            shared_host::Managed {
                control: std::sync::Arc::clone(&shared),
                properties,
                rate: playback_rate,
                pointer_policy: wlr_platform::PointerPolicy::Passthrough,
            },
        );
        return web::finish(result, control.native_retired(shared.cleanup_confirmed()));
    }
    if is_mirror {
        // Reuse the ordinary content/shader/script preparation above. Only the
        // explicit presentation owner changes; defaults and manager launches do not.
        let _termination = if worker_signals.is_some() {
            None
        } else {
            Some(termination::install(&mut worker_stop)?)
        };
        let group = (effective_volume > 0)
            .then(|| audio::GroupPolicy::new(project, audio.group.as_deref()))
            .transpose()?;
        let sound = group.as_ref().map(|group| {
            (
                wlr_audio::PlaybackOptions {
                    sink: audio.sink.clone(),
                    volume: f32::from(effective_volume) / 100.,
                    muted: false,
                },
                group.client(),
            )
        });
        let start = if let Some(source) = scene.as_mut() {
            shared_host::GroupStart::Scene(scene_producer::Start {
                scene: source,
                scripts: script_factory
                    .as_mut()
                    .context("mirror script factory missing")?,
                management: None,
                stop: &worker_stop,
                monitor: audio.analysis_source(&command),
                sound,
                placement,
                images: image_cache.clone(),
            })
        } else {
            shared_host::GroupStart::Video(shared_host::VideoStart {
                input: wlr_content::open_project_file(project, metadata.file())?,
                output: video_output,
                sound,
                management: None,
                stop: &worker_stop,
                placement,
            })
        };
        let duration = Duration::from_secs_f64(duration);
        if command == "mirror-background" {
            shared_host::run_background(
                start,
                display_gpu,
                mirror_screens,
                duration,
                presentation_mode,
                mirror_measurement,
            )?;
        } else {
            shared_host::run_bounded(
                start,
                display_gpu,
                mirror_views,
                duration,
                presentation_mode,
                mirror_measurement,
            )?;
        }
        println!("{command} completed");
        return Ok(());
    }
    if command == "preview" || command == "background" {
        if !duration.is_finite() || !(0.1..=3600.).contains(&duration) {
            bail!("duration must be finite in .1..3600 seconds");
        }
        let mode = if command == "background" {
            wlr_platform::OutputMode::Background {
                output: monitor.context("background requires --monitor OUTPUT")?,
            }
        } else {
            let [width, height] = size.unwrap_or([860, 360]);
            wlr_platform::OutputMode::Preview { width, height }
        };
        let mut options = wlr_platform::RunOptions {
            mode,
            duration: if forever {
                None
            } else {
                Some(Duration::from_secs_f64(duration))
            },
            max_fps: fps,
            fps_mode,
            pointer_policy,
            stop: wlr_platform::StopToken::default(),
            hold: wlr_platform::SurfaceHold::default(),
            compositor_ipc: crate::manager_runtime::desktop_signals::compositor_ipc(),
        };
        let _termination = if let Some(control) = &management {
            options.stop = control.stop_token();
            None
        } else if worker_signals.is_some() {
            options.stop = worker_stop.clone();
            None
        } else {
            Some(termination::install(&mut options.stop)?)
        };
        // Entry access is checked without claiming decoder or GPU readiness.
        let video_input = (metadata.kind() == wlr_content::ProjectKind::Video)
            .then(|| wlr_content::open_project_file(project, metadata.file()))
            .transpose()?;
        if let Some(control) = &management {
            control.waiting(if video_input.is_some() {
                "video entry access validated; decoder not started"
            } else {
                "scene CPU content validated; renderer not started"
            })?;
        }
        let sound_group = in_process_sound
            .then(|| audio::GroupPolicy::new(project, audio.group.as_deref()))
            .transpose()?
            .map(|group| match &management {
                Some(control) => group.held(control.audio_permission()),
                None => group,
            });
        let scene_stop = options.stop;
        let properties = live_properties::LiveProperties::new(
            resolved.properties().clone(),
            scene.as_ref().and_then(|scene| {
                scene_property_bindings(&resolved, assets.as_deref()).map(|bindings| {
                    live_properties::SceneTargets::new(bindings, object_images, scene)
                })
            }),
        );
        let sound = sound_group.as_ref().map(|group| {
            (
                wlr_audio::PlaybackOptions {
                    sink: audio.sink.clone(),
                    volume: f32::from(effective_volume) / 100.,
                    muted: false,
                },
                group.client(),
            )
        });
        let start = if let Some(scene) = &mut scene {
            shared_host::GroupStart::Scene(scene_producer::Start {
                scene,
                scripts: script_factory
                    .as_mut()
                    .context("scene script factory missing")?,
                management: management.as_ref(),
                stop: &scene_stop,
                monitor: audio.analysis_source(&command),
                sound,
                placement,
                images: image_cache.clone(),
            })
        } else {
            shared_host::GroupStart::Video(shared_host::VideoStart {
                input: video_input.context("video entry missing")?,
                output: video_output,
                sound,
                management: management.as_ref(),
                stop: &scene_stop,
                placement,
            })
        };
        let mut measurement = measurement::Run::from_env(options.max_fps);
        let report = shared_host::single::run_single(
            start,
            options.mode,
            display_gpu,
            shared_host::single::Options {
                duration: options.duration,
                member: shared_host::single::MemberOptions {
                    pointer_policy: options.pointer_policy,
                    fps_mode: options.fps_mode,
                    max_fps: options.max_fps,
                },
                mode: presentation_mode,
                properties: Some(properties),
                rate: playback_rate,
            },
            &mut measurement,
        );
        if let Some(packet) = measurement.finish()
            && let Err(error) = measurement::emit(packet)
        {
            eprintln!("measurement export unavailable: {error:#}");
        }
        let report = report?;
        println!(
            "presentation ended: {:?}; {} frames in {:.3}s",
            report.reason,
            report.frames_presented,
            report.elapsed.as_secs_f64()
        );
        return Ok(());
    }
    if command != "capture" {
        bail!("unknown command {command}");
    }
    let gpu = gpu_policy::process()?.open()?;
    println!("adapter: {:?}", gpu.adapter.get_info());
    let (size, rgba) = if let Some(mut scene) = scene {
        let factory = script_factory
            .as_mut()
            .context("scene script factory missing")?;
        factory.restore(&mut scene)?;
        let mut live = factory.lease_live()?;
        let size = size.unwrap_or([scene.width, scene.height]);
        let capture_bytes = wlr_render::SceneRenderer::capture_gpu_bytes(size);
        let new_renderer = |scene: &wlr_content::Scene| {
            wlr_render::SceneRenderer::new_with_reserved(
                &gpu,
                scene,
                wgpu::TextureFormat::Rgba8Unorm,
                capture_bytes,
            )
        };
        let mut renderer = match &mut live {
            Some(lease) => lease.get().prepare_scene(&mut scene, new_renderer),
            None => new_renderer(&scene),
        }?;
        renderer.set_placement(placement);
        let mut videos = scene_video::SceneVideos::open(
            &scene,
            &renderer,
            wlr_video::PrepareCancel::stopped_by(worker_stop.shared_flag()),
        )?;
        let mut scripts = match factory.launch(&mut scene, management.as_ref(), &worker_stop) {
            Ok(scripts) => scripts,
            Err(primary) => return web::finish(Err(primary), videos.stop()),
        };
        let result = (|| -> Result<_> {
            videos.capture(&mut renderer, &gpu, Duration::from_secs_f64(time))?;
            if let Some(scripts) = &mut scripts {
                scripts.prepare_capture(&mut renderer)?;
            }
            if let Some(lease) = &mut live {
                renderer.set_live_external_gpu_bytes(capture_bytes);
                lease
                    .get()
                    .run_capture(&mut renderer, &gpu, time, &worker_stop)?;
            }
            let sample = capture_cursor
                .map(|cursor| scene_pointer::surface_uv(cursor, size))
                .map(|uv| uv.context("--cursor outside the capture --size"))
                .transpose()?;
            renderer.set_camera_sample(sample, size)?;
            if scene.parallax.is_some() {
                // Holding the pointer from scene start lets parallax smooth over [0, time].
                renderer.advance_camera(Duration::ZERO)?;
                renderer.advance_camera(Duration::from_secs_f64(time))?;
            }
            let pixels = renderer.capture(&gpu, size, Duration::from_secs_f64(time), epoch)?;
            // Read by the corpus identity test (decision `render/visible-crop-native-chains`).
            eprintln!("visible-crop engaged={}", renderer.visible_crop_engaged());
            Ok((size, pixels))
        })();
        let cleanup = scripts
            .as_mut()
            .map_or(Ok(()), scene_script_host::Session::stop_and_retire);
        web::finish(web::finish(result, cleanup), videos.stop())?
    } else {
        let mut video = video::VideoPlayback::new_with_output(
            wlr_content::open_project_file(project, metadata.file())?,
            video::renderable_output(video_output, &gpu),
            wlr_video::VideoDecodePolicy::Software,
            &wlr_video::PrepareCancel::stopped_by(worker_stop.shared_flag()),
        )?;
        let result = (|| -> Result<_> {
            let frame = video.capture_output(Duration::from_secs_f64(time))?;
            eprintln!(
                "video-color policy={} actual_output={}",
                video_color.name(),
                frame.output_label()
            );
            let size = size.unwrap_or(frame.extent());
            let mut renderer =
                wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
            renderer.set_placement(placement);
            video::upload_decoded_frame(&mut renderer, &gpu, &frame.into_event())?;
            Ok((size, renderer.capture(&gpu, size)?))
        })();
        let stop = video.stop();
        let captured = result?;
        stop?;
        captured
    };
    save_png(&output, &rgba, size)?;
    println!(
        "captured {}x{} at t={time} to {}",
        size[0],
        size[1],
        output.display()
    );
    Ok(())
}

/// Parses `--position X,Y`: two decimal numbers in 0..1 (point as the decimal
/// separator); 0 is the left/top edge, 1 the right/bottom, 0.5 the center.
fn parse_position(value: &str) -> Result<[f64; 2]> {
    let (x, y) = value
        .split_once(',')
        .context("--position must be X,Y with numbers in 0..1")?;
    let axis = |text: &str, name: &str| {
        text.trim()
            .parse::<f64>()
            .with_context(|| format!("--position {name} is not a number"))
    };
    let position = [axis(x, "X")?, axis(y, "Y")?];
    anyhow::ensure!(
        position
            .iter()
            .all(|axis| axis.is_finite() && (0.0..=1.0).contains(axis)),
        "--position X,Y must be finite numbers in 0..1"
    );
    Ok(position)
}

/// Parses capture `--cursor X,Y` in output pixels, top-left origin.
fn parse_cursor(value: &str) -> Result<[f64; 2]> {
    let (x, y) = value.split_once(',').context("cursor must be X,Y")?;
    let cursor = [x.trim().parse::<f64>()?, y.trim().parse::<f64>()?];
    anyhow::ensure!(
        cursor.iter().all(|value| value.is_finite() && *value >= 0.),
        "cursor must be finite nonnegative pixels"
    );
    Ok(cursor)
}

fn save_png(output: &std::path::Path, rgba: &[u8], size: [u32; 2]) -> Result<()> {
    image::save_buffer_with_format(
        output,
        rgba,
        size[0],
        size[1],
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .context("writing PNG")?;
    Ok(())
}

/// Bindings of the scene document; a failure only disables changes in place.
fn scene_property_bindings(
    resolved: &wlr_content::ResolvedProject,
    assets: Option<&std::path::Path>,
) -> Option<wlr_content::ScenePropertyBindings> {
    match wlr_content::ScenePropertyBindings::load(resolved, assets) {
        Ok(bindings) => Some(bindings),
        Err(error) => {
            eprintln!("user properties will need a new preparation: {error}");
            None
        }
    }
}

fn parse_mirror_view(value: &str) -> Result<shared_host::View> {
    let (extent, cap) = value
        .split_once('@')
        .context("view must be WIDTHxHEIGHT@FPS")?;
    let (width, height) = extent
        .split_once('x')
        .context("view must be WIDTHxHEIGHT@FPS")?;
    let size = [width.parse::<u32>()?, height.parse::<u32>()?];
    let max_fps = cap.parse::<u32>()?;
    anyhow::ensure!(
        size.iter().all(|side| (1..=8192).contains(side))
            && u64::from(size[0]) * u64::from(size[1]) <= 32_000_000,
        "view extent exceeds renderer profile"
    );
    anyhow::ensure!(
        wlr_control::protocol::FPS_RANGE.contains(&max_fps),
        "view upper cap must be in 1..{}",
        wlr_control::protocol::MAX_FPS
    );
    Ok(shared_host::View { size, max_fps })
}

fn in_process_wallpaper_sound(
    kind: wlr_content::ProjectKind,
    effective_volume: u8,
    managed: bool,
    controller_audio: bool,
) -> bool {
    use wlr_content::ProjectKind::{Scene, Video};

    effective_volume > 0 && !controller_audio && (kind == Video || kind == Scene && !managed)
}

/// `--playback-rate` against the project: the kind's range (Web refused);
/// Scene sound the CLI plays itself is not stretched, so a rate other than 1
/// needs it off (under the manager the actor stretches hosted sound).
fn check_playback_rate(
    rate: wlr_control::protocol::PlaybackRate,
    kind: wlr_content::ProjectKind,
    cli_scene_sound: bool,
) -> Result<()> {
    playback_rate::check(rate, kind)?;
    anyhow::ensure!(
        rate.is_normal() || !cli_scene_sound,
        "--playback-rate {rate} with scene sound plays only under the manager; set --audio-volume 0"
    );
    Ok(())
}

/// `--fps-mode`/`--divisor`/`--fps` of preview and background: the divisor
/// comes with `refresh-divisor` only, and then sets the rate alone.
fn cli_fps_mode(
    mode: Option<&str>,
    divisor: Option<u64>,
    fps_explicit: bool,
) -> Result<wlr_platform::FpsMode> {
    let mode = wlr_platform::FpsMode::parse(mode.unwrap_or("cap"), divisor).map_err(|error| {
        anyhow::anyhow!("--fps-mode/--divisor: {error} (refresh-divisor takes --divisor 1..8)")
    })?;
    anyhow::ensure!(
        mode.divisor().is_none() || !fps_explicit,
        "--fps is not valid with --fps-mode refresh-divisor; --divisor N sets the rate"
    );
    Ok(mode)
}

fn parse_mirror_screen(value: &str) -> Result<shared_host::BackgroundView> {
    let (name, cap) = value
        .rsplit_once('@')
        .context("screen must be OUTPUT@FPS[:MODE] or OUTPUT@refresh-divisor:N")?;
    anyhow::ensure!(
        !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control),
        "screen output name must contain 1..256 bytes without control characters"
    );
    // The mode follows the cap: an output name may itself contain ':'.
    if let Some(divisor) = cap.strip_prefix("refresh-divisor:") {
        let divisor = divisor
            .parse::<u64>()
            .context("screen divisor must be 1..8")?;
        let fps_mode = wlr_platform::FpsMode::parse("refresh-divisor", Some(divisor))
            .map_err(anyhow::Error::msg)?;
        return Ok(shared_host::BackgroundView {
            name: name.to_owned(),
            max_fps: fps_mode
                .divisor()
                .expect("refresh-divisor parsed with its divisor")
                .producer_fps(),
            fps_mode,
        });
    }
    let (cap, fps_mode) = match cap.split_once(':') {
        None => (cap, wlr_platform::FpsMode::Cap),
        Some((_, "refresh-divisor")) => {
            bail!("screen refresh-divisor takes a divisor: OUTPUT@refresh-divisor:N")
        }
        Some((cap, mode)) => (
            cap,
            wlr_platform::FpsMode::parse(mode, None).map_err(anyhow::Error::msg)?,
        ),
    };
    let max_fps = cap.parse::<u32>()?;
    anyhow::ensure!(
        wlr_control::protocol::FPS_RANGE.contains(&max_fps),
        "screen upper cap must be in 1..{}",
        wlr_control::protocol::MAX_FPS
    );
    Ok(shared_host::BackgroundView {
        name: name.to_owned(),
        max_fps,
        fps_mode,
    })
}

fn validate_mirror_screens(screens: &[shared_host::BackgroundView]) -> Result<u32> {
    anyhow::ensure!(
        (1..=4).contains(&screens.len()),
        "mirror-background requires 1..4 --screen OUTPUT@FPS arguments"
    );
    for (index, screen) in screens.iter().enumerate() {
        anyhow::ensure!(
            !screens[..index]
                .iter()
                .any(|other| other.name == screen.name),
            "mirror-background repeats output {:?}",
            screen.name
        );
    }
    screens
        .iter()
        .map(|screen| screen.max_fps)
        .max()
        .context("mirror screens validated nonempty")
}

/// `START_NS:END_NS`: two decimal CLOCK_MONOTONIC nanoseconds, `START < END`.
fn parse_measurement_window(value: &str) -> Result<[u64; 2]> {
    let decimal = |text: &str| {
        (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse::<u64>().ok())
            .flatten()
    };
    value
        .split_once(':')
        .and_then(|(start, end)| Some([decimal(start)?, decimal(end)?]))
        .filter(|[start, end]| start < end)
        .context("--measurement takes START_NS:END_NS of CLOCK_MONOTONIC")
}

#[cfg(test)]
mod mirror_measurement_tests {
    use super::*;

    const BINDING: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn refusal(arguments: &[&str]) -> String {
        format!(
            "{:#}",
            run_wallpaper(
                arguments.iter().map(|argument| (*argument).to_owned()),
                None
            )
            .expect_err("the request is refused")
        )
    }

    #[test]
    fn measurement_manifest_label_is_required_and_never_enables_measurement_alone() {
        for (arguments, expected) in [
            (
                vec![
                    "mirror-background",
                    "missing-project",
                    "--measurement",
                    "1:2",
                ],
                "requires --measurement-source-binding",
            ),
            (
                vec![
                    "mirror-background",
                    "missing-project",
                    "--measurement-source-binding",
                    BINDING,
                ],
                "requires --measurement",
            ),
            (
                vec![
                    "mirror-background",
                    "missing-project",
                    "--measurement",
                    "1:2",
                    "--measurement-source-binding",
                    "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                ],
                "64 lowercase hex digits",
            ),
            (
                vec![
                    "mirror-background",
                    "missing-project",
                    "--measurement",
                    "1:2",
                    "--measurement-source-binding",
                    "abc",
                ],
                "64 lowercase hex digits",
            ),
        ] {
            let error = refusal(&arguments);
            assert!(
                error.contains(expected),
                "expected {expected:?}, got {error}"
            );
        }
    }

    #[test]
    fn measurement_window_is_parsed_before_content_loading() {
        for window in ["5", "10:5", "5:5", "a:b", "+1:2", "1:", ":2", "1:2:3"] {
            let error = refusal(&[
                "mirror-background",
                "missing-project",
                "--screen",
                "eDP-1@60",
                "--measurement",
                window,
                "--measurement-source-binding",
                BINDING,
            ]);
            assert!(
                error.contains("--measurement takes START_NS:END_NS of CLOCK_MONOTONIC"),
                "{window:?}: {error}"
            );
        }
        assert!(
            refusal(&["mirror-background", "missing-project", "--measurement"])
                .contains("missing value after --measurement")
        );
        assert!(
            refusal(&["preview", "missing-project", "--measurement", "1:2"])
                .contains("only valid for mirror commands")
        );
        assert!(
            refusal(&[
                "mirror-background",
                "missing-project",
                "--screen",
                "eDP-1@60",
                "--measurement",
                "1:2",
            ])
            .contains("requires --measurement-source-binding")
        );
        // The deadline and caps follow the ordinary mirror rules: the request
        // reaches the project.
        for arguments in [
            vec![
                "mirror-background",
                "missing-project",
                "--screen",
                "eDP-1@60",
                "--screen",
                "HDMI-A-1@144",
                "--duration",
                "20",
            ],
            vec![
                "mirror-preview",
                "missing-project",
                "--view",
                "64x64@60",
                "--view",
                "64x64@120",
                "--duration",
                "15",
            ],
        ] {
            let mut arguments = arguments;
            arguments.extend([
                "--measurement",
                "1000000000:3000000000",
                "--measurement-source-binding",
                BINDING,
            ]);
            let error = refusal(&arguments);
            assert!(
                error.contains("wallpaper missing-project"),
                "{arguments:?}: {error}"
            );
        }
        for (arguments, expected) in [
            (
                vec![
                    "mirror-preview",
                    "missing-project",
                    "--view",
                    "64x64@60",
                    "--view",
                    "64x64@60",
                    "--duration",
                    "21",
                ],
                "duration must be finite in .1..20",
            ),
            (
                vec![
                    "mirror-background",
                    "missing-project",
                    "--screen",
                    "eDP-1@60",
                    "--duration",
                    "3601",
                ],
                "duration must be finite in .1..3600",
            ),
        ] {
            let mut arguments = arguments;
            arguments.extend([
                "--measurement",
                "1:2",
                "--measurement-source-binding",
                BINDING,
            ]);
            let error = refusal(&arguments);
            assert!(
                error.contains(expected),
                "expected {expected:?}, got {error}"
            );
        }
    }

    #[test]
    fn measurement_refuses_a_video_mirror() {
        let project = tempfile::tempdir().expect("temporary project");
        std::fs::write(
            project.path().join("project.json"),
            r#"{"type":"video","file":"clip.mp4"}"#,
        )
        .expect("project.json");
        let path = project.path().to_str().expect("UTF-8 temporary path");
        let error = refusal(&[
            "mirror-background",
            path,
            "--screen",
            "eDP-1@60",
            "--measurement",
            "1:2000000000",
            "--measurement-source-binding",
            BINDING,
        ]);
        assert!(
            error.contains("--measurement is defined for Scene and Web mirrors"),
            "{error}"
        );
    }
}

#[cfg(test)]
mod mirror_screen_tests {
    use super::*;

    #[test]
    fn distinct_output_names_keep_independent_caps_and_select_one_source_cap() {
        let screens = [
            parse_mirror_screen("eDP-1@120").expect("internal output"),
            parse_mirror_screen("HDMI-A-1@60").expect("external output"),
        ];
        assert_eq!(screens[0].name, "eDP-1");
        assert_eq!(screens[1].max_fps, 60);
        assert_eq!(
            validate_mirror_screens(&screens).expect("distinct outputs"),
            120
        );
        assert_eq!(
            validate_mirror_screens(&screens[..1]).expect("one output"),
            120
        );
        let duplicate = [
            parse_mirror_screen("eDP-1@120").expect("first output"),
            parse_mirror_screen("eDP-1@60").expect("same output, different cap"),
        ];
        assert!(validate_mirror_screens(&duplicate).is_err());
        for invalid in [
            "eDP-1",
            "@60",
            "eDP-1@0",
            "eDP-1@241",
            "eDP-1@NaN",
            "eDP-1\n@60",
        ] {
            assert!(
                parse_mirror_screen(invalid).is_err(),
                "invalid screen {invalid:?}"
            );
        }
        assert!(parse_mirror_screen(&format!("{}@60", "x".repeat(257))).is_err());
    }

    #[test]
    fn one_background_screen_keeps_its_cap_and_empty_or_excess_lists_are_rejected() {
        for cap in [60, 180] {
            let screens =
                [parse_mirror_screen(&format!("eDP-1@{cap}")).expect("one physical output")];
            assert_eq!(
                validate_mirror_screens(&screens).expect("single source path"),
                cap
            );
        }
        assert!(validate_mirror_screens(&[]).is_err());
        let screens: Vec<_> = (0..5)
            .map(|index| {
                parse_mirror_screen(&format!("output-{index}@60")).expect("distinct output")
            })
            .collect();
        assert_eq!(
            validate_mirror_screens(&screens[..4]).expect("maximum four"),
            60
        );
        assert!(validate_mirror_screens(&screens).is_err());
    }

    #[test]
    fn invalid_background_requests_stop_before_project_or_native_preparation() {
        for (arguments, expected) in [
            (
                vec!["preview", "missing-project", "--screen", "eDP-1@60"],
                "--screen is only valid",
            ),
            (
                vec!["mirror-background", "missing-project", "--view", "1x1@60"],
                "--view is only valid",
            ),
            (
                vec!["mirror-background", "missing-project", "--forever"],
                "--forever is available only",
            ),
            (
                vec!["mirror-background", "missing-project", "--fps", "60"],
                "specify FPS in each",
            ),
            (
                vec!["mirror-background", "missing-project"],
                "requires 1..4",
            ),
            (
                vec!["mirror-background", "missing-project", "--duration", "NaN"],
                "duration must be finite",
            ),
            (
                vec![
                    "mirror-background",
                    "missing-project",
                    "--duration",
                    "3600.1",
                ],
                "duration must be finite in .1..3600",
            ),
            (
                vec!["mirror-preview", "missing-project", "--duration", "20.1"],
                "duration must be finite in .1..20",
            ),
            (
                vec!["mirror-background", "missing-project", "--monitor", "eDP-1"],
                "use --view or --screen",
            ),
            (
                vec!["inspect", "missing-project", "--video-color", "gpu"],
                "--video-color is only valid for capture, preview, background and mirror commands",
            ),
            (
                vec!["preview", "missing-project", "--video-color", "auto"],
                "video color must be gpu or cpu",
            ),
        ] {
            let error = run_wallpaper(arguments.into_iter().map(str::to_owned), None)
                .expect_err("invalid mirror request must fail before opening a project");
            assert!(
                error.to_string().contains(expected),
                "expected {expected:?}, got {error}"
            );
        }
    }

    #[test]
    fn mirror_preview_refuses_a_web_project() {
        let project = tempfile::tempdir().expect("temporary project");
        std::fs::write(
            project.path().join("project.json"),
            r#"{"type":"web","file":"index.html"}"#,
        )
        .expect("project.json");
        std::fs::write(project.path().join("index.html"), "<p>web</p>").expect("index.html");
        let path = project.path().to_str().expect("UTF-8 temporary path");
        let error = run_wallpaper(
            [
                "mirror-preview",
                path,
                "--view",
                "640x360@30",
                "--view",
                "640x360@30",
            ]
            .into_iter()
            .map(str::to_owned),
            None,
        )
        .expect_err("a Web mirror preview is refused before the browser starts");
        assert!(
            error
                .to_string()
                .contains("mirror-preview requires a Scene or Video project"),
            "{error:#}"
        );
    }
}

#[cfg(test)]
mod fps_mode_cli_tests {
    use super::*;

    #[test]
    fn screen_mode_suffix_is_optional_closed_and_names_may_contain_colons() {
        let plain = parse_mirror_screen("DP-1@60").unwrap();
        assert_eq!(
            (plain.max_fps, plain.fps_mode),
            (60, wlr_platform::FpsMode::Cap)
        );
        let divided = parse_mirror_screen("output:1@refresh-divisor:2").unwrap();
        assert_eq!(divided.name, "output:1");
        assert_eq!(
            divided.fps_mode,
            wlr_platform::FpsMode::RefreshDivisor(wlr_platform::RefreshDivisor::new(2).unwrap())
        );
        assert_eq!(divided.max_fps, 120);
        for bad in [
            "DP-1@30:output",
            "DP-1@60:",
            "DP-1@60:divisor",
            "DP-1@:cap",
            "DP-1@:output",
            "DP-1@60:cap:cap",
            "DP-1@72:refresh-divisor",
            "DP-1@refresh-divisor:0",
            "DP-1@refresh-divisor:9",
            "DP-1@refresh-divisor:",
            "@refresh-divisor:2",
        ] {
            assert!(parse_mirror_screen(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn divisor_flag_comes_only_with_refresh_divisor_and_without_fps() {
        let two =
            wlr_platform::FpsMode::RefreshDivisor(wlr_platform::RefreshDivisor::new(2).unwrap());
        assert_eq!(
            cli_fps_mode(Some("refresh-divisor"), Some(2), false).unwrap(),
            two
        );
        assert_eq!(
            cli_fps_mode(None, None, true).unwrap(),
            wlr_platform::FpsMode::Cap
        );
        for (mode, divisor, fps) in [
            (Some("output"), None, true),
            (Some("refresh-divisor"), None, false),
            (Some("refresh-divisor"), Some(0), false),
            (Some("refresh-divisor"), Some(9), false),
            (Some("refresh-divisor"), Some(2), true),
            (None, Some(2), false),
            (Some("cap"), Some(2), false),
            (Some("output"), Some(1), false),
        ] {
            assert!(
                cli_fps_mode(mode, divisor, fps).is_err(),
                "{mode:?} {divisor:?} fps {fps}"
            );
        }
        let error = cli_fps_mode(Some("refresh-divisor"), Some(2), true).unwrap_err();
        assert!(error.to_string().contains("--fps is not valid"), "{error}");
        // Through the whole command line, before any project is opened.
        let error = run_wallpaper(
            ["preview", "missing-project", "--divisor", "2"]
                .into_iter()
                .map(str::to_owned),
            None,
        )
        .expect_err("a divisor without its mode");
        assert!(error.to_string().contains("--divisor"), "{error}");
    }

    #[test]
    fn global_fps_mode_is_rejected_for_mirror_commands() {
        let error = run_wallpaper(
            [
                "mirror-background",
                "missing-project",
                "--fps-mode",
                "refresh-divisor",
            ]
            .into_iter()
            .map(str::to_owned),
            None,
        )
        .expect_err("mirror commands take the mode per screen");
        assert!(error.to_string().contains("each --screen"), "{error}");
    }

    #[test]
    fn managed_scene_workers_leave_sound_to_the_controller_but_video_stays_local() {
        use wlr_content::ProjectKind::{Scene, Video};

        assert!(!in_process_wallpaper_sound(Scene, 30, true, false));
        assert!(!in_process_wallpaper_sound(Scene, 30, true, true));
        assert!(in_process_wallpaper_sound(Scene, 30, false, false));
        assert!(in_process_wallpaper_sound(Video, 30, true, false));
        assert!(in_process_wallpaper_sound(Video, 30, false, false));
        assert!(!in_process_wallpaper_sound(Scene, 0, false, false));
        assert!(!in_process_wallpaper_sound(Video, 0, true, false));
    }

    #[test]
    fn playback_rate_flag_is_refused_before_opening_the_project() {
        for (arguments, expected) in [
            (
                vec!["capture", "missing-project", "--playback-rate", "2"],
                "--playback-rate is only valid for preview and background",
            ),
            (
                vec!["mirror-preview", "missing-project", "--playback-rate", "2"],
                "--playback-rate is only valid for preview and background",
            ),
            (
                vec!["preview", "missing-project", "--playback-rate", "1.005"],
                "not a multiple of 0.01",
            ),
            (
                vec!["background", "missing-project", "--playback-rate", "4.01"],
                "outside 0.25..=4",
            ),
            (
                vec!["preview", "missing-project", "--playback-rate", "fast"],
                "--playback-rate",
            ),
        ] {
            let error = run_wallpaper(arguments.iter().map(|arg| (*arg).to_owned()), None)
                .expect_err("an invalid rate fails before the project is opened");
            assert!(
                error.to_string().contains(expected),
                "{arguments:?}: expected {expected:?}, got {error}"
            );
        }
    }

    #[test]
    fn playback_rate_is_checked_against_the_kind_and_cli_scene_sound() {
        use wlr_content::ProjectKind;
        use wlr_control::protocol::PlaybackRate;
        let rate = |hundredths| PlaybackRate::from_hundredths(hundredths).expect("on the grid");
        let cases = [
            (rate(400), ProjectKind::Scene, false, None),
            (rate(200), ProjectKind::Video, false, None),
            (rate(201), ProjectKind::Video, false, Some("out-of-range")),
            (rate(150), ProjectKind::Web, false, Some("web-unsupported")),
            (
                rate(150),
                ProjectKind::Scene,
                true,
                Some("only under the manager"),
            ),
            // Normal speed is always accepted, with CLI scene sound and for Web.
            (PlaybackRate::NORMAL, ProjectKind::Web, true, None),
            (PlaybackRate::NORMAL, ProjectKind::Scene, true, None),
        ];
        for (rate, kind, sound, expected) in cases {
            let result = check_playback_rate(rate, kind, sound);
            match expected {
                None => assert!(result.is_ok(), "{rate} {kind:?}: {result:?}"),
                Some(text) => {
                    let error = result.expect_err("refused");
                    assert!(
                        error.to_string().contains(text),
                        "{rate} {kind:?}: expected {text:?}, got {error}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod mirror_view_tests {
    use super::*;

    #[test]
    fn independent_view_extents_and_upper_caps_are_validated_without_starting_a_source() {
        let first = parse_mirror_view("3840x2160@60").expect("4K60 view");
        let second = parse_mirror_view("1920x1080@144").expect("1080p144 view");
        assert_eq!((first.size, first.max_fps), ([3840, 2160], 60));
        assert_eq!((second.size, second.max_fps), ([1920, 1080], 144));
        for invalid in [
            "1920x1080",
            "1920@60",
            "0x1080@60",
            "8193x1@60",
            "8192x8192@60",
            "1920x1080@0",
            "1920x1080@241",
            "4294967296x1@60",
            "1x1@60@60",
        ] {
            assert!(
                parse_mirror_view(invalid).is_err(),
                "invalid view {invalid}"
            );
        }
    }
}

#[cfg(test)]
mod placement_cli_tests {
    use super::*;

    #[test]
    fn position_is_two_decimal_numbers_in_unit_range() {
        assert_eq!(parse_position("0,1").unwrap(), [0., 1.]);
        assert_eq!(parse_position("0.25, 0.75").unwrap(), [0.25, 0.75]);
        for bad in [
            "0.5", "0,5,0.5", "1.5,0.5", "-0.1,0.5", "NaN,0.5", "0.5,inf", "x,0.5", "",
        ] {
            assert!(parse_position(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn invalid_fit_or_position_stops_before_the_project() {
        for (arguments, expected) in [
            (
                vec!["capture", "missing-project", "--fit", "fill"],
                "--fit must be cover|contain|stretch",
            ),
            (
                vec!["preview", "missing-project", "--position", "0.5;0.5"],
                "--position must be X,Y",
            ),
            (
                vec!["background", "missing-project", "--position", "2,0.5"],
                "finite numbers in 0..1",
            ),
            (
                vec![
                    "background",
                    "missing-project",
                    "--fit",
                    "contain",
                    "--position",
                    "0,0.5",
                ],
                "position applies only to cover",
            ),
        ] {
            let error = run_wallpaper(arguments.into_iter().map(str::to_owned), None)
                .expect_err("invalid placement must fail before opening a project");
            assert!(
                format!("{error:#}").contains(expected),
                "expected {expected:?}, got {error:#}"
            );
        }
    }
}

#[cfg(test)]
mod system_font_roots_tests {
    use super::*;

    #[test]
    fn font_roots_follow_the_os_table() {
        let roots = system_font_roots_for;
        assert_eq!(
            roots("linux"),
            [
                PathBuf::from("/usr/share/fonts"),
                PathBuf::from("/usr/local/share/fonts")
            ]
        );
        assert_eq!(
            roots("macos"),
            [
                PathBuf::from("/System/Library/Fonts"),
                PathBuf::from("/Library/Fonts")
            ]
        );
        assert!(roots("windows").is_empty());
        assert_eq!(system_font_roots(), roots(std::env::consts::OS));
    }
}
