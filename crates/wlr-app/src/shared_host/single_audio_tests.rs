use super::{MemberOptions, Options, run_single};
use crate::{
    audio::GroupPolicy,
    measurement,
    presentation::Mode,
    shared_host::{GroupStart, VideoStart},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    env,
    fs::File,
    path::Path,
    process::{self, Command},
    thread,
    time::{Duration, Instant},
};
use wlr_audio::PlaybackOptions;
use wlr_control::protocol::PlaybackRate;
use wlr_platform::{FpsMode, OutputMode, PointerPolicy, StopReason, StopToken};

const MAX_FPS: u32 = 10;
const INPUT_TIMEOUT: Duration = Duration::from_secs(5);
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(8);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Deserialize)]
struct SinkInput {
    index: u32,
    sink: u32,
    corked: bool,
    mute: bool,
}

fn own_inputs(sink: &str) -> Result<Vec<SinkInput>> {
    let list = |args: &[&str]| -> Result<String> {
        let output = Command::new("/usr/bin/timeout")
            .args(["--kill-after=0.5s", "1s", "/usr/bin/pactl"])
            .args(args)
            .output()
            .context("starting bounded pactl inventory")?;
        ensure!(
            output.status.success(),
            "bounded pactl inventory {args:?} failed with {}",
            output.status
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    let sinks = list(&["list", "short", "sinks"])?;
    let index: u32 = sinks
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let index = fields.next()?;
            (fields.next()? == sink).then_some(index)
        })
        .with_context(|| format!("owned sink {sink:?} missing"))?
        .parse()
        .context("invalid owned sink index")?;
    let inputs: Vec<SinkInput> =
        serde_json::from_str(&list(&["--format=json", "list", "sink-inputs"])?)
            .context("invalid pactl sink-input inventory")?;
    Ok(inputs
        .into_iter()
        .filter(|input| input.sink == index)
        .collect())
}

fn wait_for_playing_input(sink: &str, stop: &StopToken) -> Result<u32> {
    let deadline = Instant::now() + INPUT_TIMEOUT;
    while !stop.is_stopped() && Instant::now() < deadline {
        let inputs = own_inputs(sink)?;
        ensure!(
            inputs.len() <= 1,
            "overlapping inputs on {sink:?}: {inputs:?}"
        );
        // Pulse opens the stream corked while playback prefills its buffer.
        if let [input] = inputs.as_slice()
            && !input.corked
            && !input.mute
            && !stop.is_stopped()
            && Instant::now() < deadline
        {
            return Ok(input.index);
        }
        thread::sleep(POLL_INTERVAL);
    }
    bail!("no uncorked, unmuted input observed on {sink:?} within {INPUT_TIMEOUT:?}")
}

fn run_output(input: File, sink: &str, policy: &GroupPolicy) -> Result<u32> {
    let stop = StopToken::default();
    let start = GroupStart::Video(VideoStart {
        input,
        output: wlr_video::VideoOutput::RgbaSrgb,
        sound: Some((
            PlaybackOptions {
                sink: Some(sink.to_owned()),
                volume: 0.2,
                muted: false,
            },
            policy.client(),
        )),
        management: None,
        stop: &stop,
        placement: wlr_render::Placement::default(),
    });
    let mut measurement = measurement::Run::from_env(MAX_FPS);
    let (report, observed) = thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let observed = wait_for_playing_input(sink, &stop);
            stop.stop();
            observed
        });
        let report = run_single(
            start,
            OutputMode::Preview {
                width: 320,
                height: 180,
            },
            super::EarlyGpu::inline(|| None),
            Options {
                duration: Some(PREVIEW_TIMEOUT),
                member: MemberOptions {
                    pointer_policy: PointerPolicy::Passthrough,
                    fps_mode: FpsMode::Cap,
                    max_fps: MAX_FPS,
                },
                mode: Mode::Source,
                properties: None,
                rate: PlaybackRate::NORMAL,
            },
            &mut measurement,
        );
        stop.stop();
        (report, watcher.join().expect("Pulse sink watcher panicked"))
    });
    let report = report.context("running native video preview")?;
    let id = observed?;
    ensure!(
        report.reason == StopReason::Requested && report.frames_presented > 0,
        "preview must present video and stop on request: {report:?}"
    );
    Ok(id)
}

/// Replaces the removed `WindowPresenter` test. Each Independent Video run
/// presents frames and opens one Pulse input, then releases the input and
/// group lease before the same policy can start another output with a new input.
#[test]
#[ignore = "requires owned Pulse sink, audio video project and bounded Wayland preview"]
fn independent_video_recreation_releases_and_reacquires_group_audio() -> Result<()> {
    let sink = env::var("WLR_AUDIO_TEST_SINK").context("explicit test-owned sink required")?;
    ensure!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
    let project =
        env::var_os("WLR_AUDIO_GROUP_PROJECT").context("WLR_AUDIO_GROUP_PROJECT required")?;
    let root = Path::new(&project).canonicalize()?;
    let metadata = wlr_content::load_project(&root)?;
    ensure!(
        metadata.kind() == wlr_content::ProjectKind::Video,
        "audio video project required"
    );
    ensure!(
        ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
            .into_iter()
            .any(|name| env::var_os(name).is_some_and(|value| !value.is_empty())),
        "native Wayland preview requires WAYLAND_DISPLAY or WAYLAND_SOCKET"
    );
    ensure!(own_inputs(&sink)?.is_empty(), "owned sink must start idle");

    // Keep the policy across both outputs and isolate its lease from live playback.
    let group = format!("independent-video-audio-test-{}", process::id());
    let policy = GroupPolicy::new(&root, Some(&group))?;
    let mut previous_id = None;
    for output in ["first", "second"] {
        let input = wlr_content::open_project_file(&root, metadata.file())?;
        let id = run_output(input, &sink, &policy).with_context(|| format!("{output} output"))?;
        ensure!(
            own_inputs(&sink)?.is_empty(),
            "{output} output left a native stream on {sink:?}"
        );
        let mut contender = policy.client();
        ensure!(
            contender.poll(Instant::now())?.is_some(),
            "{output} output retained its audio group lease"
        );
        contender.finish(false);
        ensure!(
            previous_id != Some(id),
            "{output} output reused retired sink-input {id}"
        );
        previous_id = Some(id);
    }
    Ok(())
}
