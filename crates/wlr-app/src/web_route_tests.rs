//! One opt-in combined production playback-route and listener-reconnection proof.
use super::*;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    fs,
    io::Read,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};
use wlr_audio::{PlaybackSnapshot, PlaybackState};

struct CommandChild(Child);
impl Drop for CommandChild {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}
fn server(arguments: &[&str], playback: Option<&mut WebPlayback>) -> Result<String> {
    bounded_output(
        Command::new("/usr/bin/pactl").args(arguments),
        "pactl metadata/owned module operation",
        playback,
    )
}
/// Only ends a command that hangs: on a busy machine starting Python alone took 2 s.
const HANG: Duration = Duration::from_secs(60);
/// How often a playback under test is served while a command runs.
const PLAYBACK_TICK: Duration = Duration::from_millis(1);

fn bounded_output(
    command: &mut Command,
    operation: &str,
    mut playback: Option<&mut WebPlayback>,
) -> Result<String> {
    let mut child = CommandChild(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let mut output = child.0.stdout.take().context("bounded command stdout")?;
    let flags = rustix::fs::fcntl_getfl(&output)?;
    rustix::fs::fcntl_setfl(&output, flags | rustix::fs::OFlags::NONBLOCK)?;
    let exited = wlr_process::exit_watch::exit_fd(rustix::process::Pid::from_child(&child.0))?;
    let until = Instant::now() + HANG;
    let mut bytes = Vec::new();
    let mut ended = false;
    loop {
        let mut buffer = [0; 4096];
        while !ended {
            match output.read(&mut buffer) {
                Ok(0) => ended = true,
                Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
            anyhow::ensure!(
                bytes.len() <= 128 * 1024,
                "bounded server metadata exceeded"
            );
        }
        if let Some(status) = child.0.try_wait()? {
            // A final write may race the preceding WouldBlock. Reaping proves
            // this sole pipe writer is gone; drain its remaining bounded bytes.
            (&mut output)
                .take((128 * 1024 + 1 - bytes.len()) as u64)
                .read_to_end(&mut bytes)?;
            anyhow::ensure!(
                bytes.len() <= 128 * 1024,
                "bounded server metadata exceeded"
            );
            anyhow::ensure!(status.success(), "{operation} failed: {status}");
            return Ok(String::from_utf8(bytes)?.trim().to_owned());
        }
        let mut left = until.saturating_duration_since(Instant::now());
        anyhow::ensure!(!left.is_zero(), "{operation} exceeded {HANG:?}");
        if let Some(playback) = playback.as_deref_mut() {
            playback.update()?;
            left = left.min(PLAYBACK_TICK);
        }
        // More output or the exit; an ended pipe would be told again and again.
        let mut watched = vec![PollFd::new(&exited, PollFlags::IN)];
        if !ended {
            watched.push(PollFd::new(&output, PollFlags::IN));
        }
        match poll(&mut watched, Some(&Timespec::try_from(left)?)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct NativeInput {
    index: u32,
    sink: u32,
}
fn process_inputs(metadata: &str, pid: u32) -> Result<Vec<NativeInput>> {
    let property = format!("application.process.id = \"{pid}\"");
    metadata
        .split("Sink Input #")
        .skip(1)
        .filter(|block| block.lines().any(|line| line.trim() == property))
        .map(|block| {
            Ok(NativeInput {
                index: block
                    .lines()
                    .next()
                    .context("native input index")?
                    .parse()?,
                sink: block
                    .lines()
                    .find_map(|line| line.trim().strip_prefix("Sink: "))
                    .context("native input sink")?
                    .parse()?,
            })
        })
        .collect()
}

struct OwnedSink {
    name: String,
    module: Option<u32>,
}
fn unique_owned_module(
    sinks: &str,
    modules: &str,
    sink: &str,
    expected_id: Option<u32>,
    playback: Option<&mut WebPlayback>,
) -> Result<u32> {
    // This server's module JSON has no index. Resolve identity through the
    // sink's numeric owner_module, then verify complete module arguments in JSON.
    // Raw mentions catch quoted fake short-format headers inside other arguments.
    const GUARD: &str = r#"
import json,sys
sinks,modules=json.loads(sys.argv[1]),json.loads(sys.argv[2])
name=sys.argv[3]
expected=None if sys.argv[4]=='' else int(sys.argv[4])
assert isinstance(sinks,list) and isinstance(modules,list)
assert all(isinstance(item,dict) for item in sinks+modules)
owned=[item for item in sinks if item.get('name')==name]
assert len(owned)==1, 'missing/ambiguous own sink'
owner=owned[0].get('owner_module')
assert type(owner) is int and 0<=owner<=4294967295, 'invalid owner_module'
assert expected is None or owner==expected, 'changed owner_module'
needle='sink_name='+name
candidates=[]
for item in modules:
    argument=item.get('argument')
    if argument is None: argument=''
    assert isinstance(argument,str), 'invalid module arguments'
    if needle in argument: candidates.append((item,argument))
assert len(candidates)==1, 'missing/ambiguous raw own argument mention'
item,argument=candidates[0]
assert item.get('name')=='module-null-sink', 'changed module type'
assert '\n' not in argument and '\r' not in argument, 'multiline own arguments'
assert argument.split()==[needle,'rate=48000','channels=2'], 'changed full original argument order'
print(owner)
"#;
    let expected = expected_id.map_or_else(String::new, |id| id.to_string());
    let output = bounded_output(
        Command::new("/usr/bin/python3").args(["-I", "-c", GUARD, sinks, modules, sink, &expected]),
        "structured owned module guard",
        playback,
    )?;
    Ok(output.parse()?)
}
impl OwnedSink {
    fn verify(&self, mut playback: Option<&mut WebPlayback>) -> Result<()> {
        let module = self.module.context("owned module not loaded")?;
        let sinks = server(&["-f", "json", "list", "sinks"], playback.as_deref_mut())?;
        let modules = server(&["-f", "json", "list", "modules"], playback.as_deref_mut())?;
        anyhow::ensure!(
            unique_owned_module(&sinks, &modules, &self.name, Some(module), playback)? == module,
            "owned module identity changed"
        );
        Ok(())
    }
    fn load(&mut self, mut playback: Option<&mut WebPlayback>) -> Result<()> {
        anyhow::ensure!(self.module.is_none(), "module already loaded");
        let sinks = server(&["list", "short", "sinks"], playback.as_deref_mut())?;
        anyhow::ensure!(
            !sinks
                .lines()
                .any(|line| line.split_whitespace().nth(1) == Some(self.name.as_str())),
            "unique test route already exists"
        );
        let argument = format!("sink_name={}", self.name);
        let loaded = server(
            &[
                "load-module",
                "module-null-sink",
                &argument,
                "rate=48000",
                "channels=2",
            ],
            playback.as_deref_mut(),
        );
        // Preserve ownership even if live CEF servicing failed just after the
        // server created our unique module but before its ID reached stdout.
        let loaded = match loaded {
            Ok(loaded) => loaded,
            Err(error) => {
                if let (Ok(sinks), Ok(modules)) = (
                    server(&["-f", "json", "list", "sinks"], None),
                    server(&["-f", "json", "list", "modules"], None),
                ) {
                    self.module = Some(
                        unique_owned_module(&sinks, &modules, &self.name, None, None)
                            .context("refuse ambiguous module adoption after load failure")?,
                    );
                }
                return Err(error);
            }
        };
        self.module = Some(loaded.parse()?);
        self.verify(playback)?;
        eprintln!(
            "AD05 OWNED_MODULE loaded_verified id={} name={} type=module-null-sink rate=48000 channels=2",
            self.module.context("verified owned module")?,
            self.name
        );
        Ok(())
    }
    fn unload(&mut self, mut playback: Option<&mut WebPlayback>) -> Result<()> {
        if let Some(module) = self.module {
            self.verify(playback.as_deref_mut())?;
            server(&["unload-module", &module.to_string()], playback)?;
            self.module = None;
            eprintln!(
                "AD05 OWNED_MODULE unloaded_verified id={module} name={}",
                self.name
            );
        }
        Ok(())
    }
}

struct Trial {
    /// The playback and its page.
    playback: Option<(WebPlayback, WebPageId)>,
    sink: OwnedSink,
    fixture: PathBuf,
}
impl Trial {
    fn stop(&mut self) -> Result<()> {
        if let Some((playback, _)) = &mut self.playback {
            playback.stop()?;
            self.playback = None;
        }
        // Never remove the output device before PCM and MONITOR owners retire.
        self.sink.unload(None)
    }
}
impl Drop for Trial {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("AD05 cleanup failed; owned module retained: {error:#}");
        }
        let _ = fs::remove_dir_all(&self.fixture);
    }
}

#[derive(Default)]
struct FreshWindows {
    identity: Option<(u64, u64)>,
    first: Option<Instant>,
    count: usize,
}
impl FreshWindows {
    fn observe(&mut self, snapshot: &SpectrumSnapshot, valid: bool) -> bool {
        if self
            .identity
            .is_some_and(|(generation, _)| generation != snapshot.generation)
        {
            *self = Self::default();
        }
        if !valid {
            self.first = None;
            self.count = 0;
        }
        if self
            .identity
            .is_some_and(|(_, sequence)| snapshot.sequence <= sequence)
        {
            return false;
        }
        self.identity = Some((snapshot.generation, snapshot.sequence));
        let Some(at) = snapshot.captured_at.filter(|_| valid) else {
            return false;
        };
        self.count += 1;
        at.saturating_duration_since(*self.first.get_or_insert(at)) >= Duration::from_millis(500)
            && self.count >= 5
    }
}
fn peak(values: &[f32; 64]) -> usize {
    values
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map_or(0, |(i, _)| i)
}
fn positive(snapshot: &SpectrumSnapshot, after: Instant, now: Instant) -> bool {
    // Declared before native measurement: encoded amplitude .25 × policy gain .5
    // gives RMS .088388 each. Bands of the pink-noise table, by hand: 440→16,1760→36.
    snapshot.state == SpectrumState::Fresh
        && snapshot.captured_at.is_some_and(|at| {
            at >= after
                && now
                    .checked_duration_since(at)
                    .is_some_and(|age| age <= Duration::from_millis(250))
        })
        && snapshot.rms.iter().all(|rms| (0.070..=0.105).contains(rms))
        && peak(&snapshot.left).abs_diff(16) <= 1
        && peak(&snapshot.right).abs_diff(36) <= 1
        && snapshot.left[16] >= 0.08
        && snapshot.right[36] >= 0.08
        && snapshot.left[36] <= 0.005
        && snapshot.right[16] <= 0.005
}
fn bars(pixels: &[u8]) -> bool {
    if pixels.len() != 128 * 128 * 4 {
        return false;
    }
    let height = |column: usize, color: [u8; 3]| {
        (0..128usize)
            .filter(|row| pixels[(row * 128 + column) * 4..][..3] == color)
            .count()
    };
    (12..=20).contains(&height(16, [255, 0, 0]))
        && (26..=38).contains(&height(64 + 36, [0, 0, 255]))
        && height(36, [255, 0, 0]) <= 1
        && height(64 + 16, [0, 0, 255]) <= 1
}
fn black(pixels: &[u8]) -> bool {
    pixels.len() == 128 * 128 * 4
        && pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[..3] == [0, 0, 0])
}
fn healthy(snapshot: Option<PlaybackSnapshot>) -> bool {
    snapshot.is_some_and(|snapshot| {
        snapshot.state == PlaybackState::Playing
            && snapshot.error.is_none()
            && snapshot.underruns == 0
    })
}

#[derive(Clone, Copy, Default, Debug)]
struct PaintCursor {
    sequence: u64,
    timestamp: Duration,
}
fn paint(
    playback: &mut WebPlayback,
    page: &WebPageId,
    gpu: &wlr_render::Gpu,
    renderer: &mut wlr_render::FrameRenderer,
    cursor: &mut PaintCursor,
) -> Result<Option<Vec<u8>>> {
    let Some(frame) = playback.take_frame(page)? else {
        return Ok(None);
    };
    anyhow::ensure!(
        frame.generation == playback.pages.get(page.number())?.bound_view()?.generation
            && frame.sequence > cursor.sequence
            && frame.timestamp >= cursor.timestamp,
        "new current-generation authored paint required"
    );
    *cursor = PaintCursor {
        sequence: frame.sequence,
        timestamp: frame.timestamp,
    };
    renderer.upload(gpu, view(&frame)?)?;
    playback.recycle_paint(frame)?;
    Ok(Some(renderer.capture(gpu, [128, 128])?))
}
fn live(playback: &WebPlayback, wire: u64) -> Result<()> {
    anyhow::ensure!(
        playback
            .session
            .as_ref()
            .is_some_and(|session| session.epoch() == 0)
            && playback.recovery.is_none(),
        "CEF must stay alive through audio-route recovery"
    );
    anyhow::ensure!(
        playback.pcm.as_ref().context("PCM owner")?.status().0 == Some(wire),
        "authored browser wire generation changed"
    );
    Ok(())
}
fn own_input(sink: &str, playback: &mut WebPlayback) -> Result<u32> {
    let sinks = server(&["list", "short", "sinks"], Some(playback))?;
    let sink_index: u32 = sinks
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let index = fields.next()?;
            (fields.next()? == sink).then_some(index)
        })
        .context("owned sink absent")?
        .parse()?;
    let inputs = process_inputs(
        &server(&["list", "sink-inputs"], Some(playback))?,
        std::process::id(),
    )?;
    anyhow::ensure!(
        inputs.len() == 1 && inputs[0].sink == sink_index,
        "exactly one current-PID native input on own route, no fallback: {inputs:?}"
    );
    Ok(inputs[0].index)
}
/// Takes the playback and its page as a pair.
fn sustained(
    (playback, page): (&mut WebPlayback, &WebPageId),
    gpu: &wlr_render::Gpu,
    renderer: &mut wlr_render::FrameRenderer,
    cursor: &mut PaintCursor,
    wire: u64,
    after: Instant,
    previous_monitor: Option<u64>,
) -> Result<u64> {
    let deadline = after + Duration::from_secs(5);
    let barrier = *cursor;
    let mut windows = FreshWindows::default();
    while Instant::now() < deadline {
        playback.update()?;
        live(playback, wire)?;
        let snapshot = playback
            .monitor
            .as_ref()
            .context("MONITOR owner")?
            .snapshot(Instant::now());
        if let Some(pixels) = paint(playback, page, gpu, renderer, cursor)? {
            let valid = positive(&snapshot, after, Instant::now())
                && previous_monitor.is_none_or(|old| snapshot.generation > old)
                && healthy(playback.pcm.as_ref().and_then(|pcm| pcm.native_snapshot()))
                && bars(&pixels)
                && cursor.sequence > barrier.sequence
                && cursor.timestamp > barrier.timestamp;
            if windows.observe(&snapshot, valid) {
                eprintln!(
                    "AD05 positive generation={} monitor_sequence={} unique={} span_ms={} rms={:?} peaks={}/{} new_paint={cursor:?} browser_wire={wire} route_elapsed_ms={}",
                    snapshot.generation,
                    snapshot.sequence,
                    windows.count,
                    snapshot
                        .captured_at
                        .unwrap()
                        .duration_since(windows.first.unwrap())
                        .as_millis(),
                    snapshot.rms,
                    peak(&snapshot.left),
                    peak(&snapshot.right),
                    after.elapsed().as_millis()
                );
                let completed = Instant::now();
                anyhow::ensure!(
                    completed <= deadline,
                    "AD05 late positive after update/GPU capture: elapsed={:?}, limit=5s",
                    completed.duration_since(after)
                );
                return Ok(snapshot.generation);
            }
        }
        std::thread::sleep(playback.update_interval());
    }
    bail!(
        "AD05 no500ms Fresh PCM + authored GPU bars within5s after route available; monitor={:?}",
        playback
            .monitor
            .as_ref()
            .map(|monitor| monitor.snapshot(Instant::now()))
    )
}

#[test]
#[ignore = "WLR_WEB_ROUTE_RUNTIME=1 authorizes one unique owned null sink; requires frozen CEF and Vulkan"]
fn cold_missing_playback_route_then_monitor_loss_reconnect_reaches_authored_gpu() -> Result<()> {
    anyhow::ensure!(
        std::env::var("WLR_WEB_ROUTE_RUNTIME").as_deref() == Ok("1"),
        "explicit owned-module opt-in required"
    );
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let sink = format!("wlr_audio_test_route_{}_{nonce}", std::process::id());
    let fixture = std::env::temp_dir().join(&sink);
    fs::DirBuilder::new().mode(0o700).create(&fixture)?;
    let mut trial = Trial {
        playback: None,
        sink: OwnedSink {
            name: sink.clone(),
            module: None,
        },
        fixture,
    };
    eprintln!(
        "AD05 OWNED_TRIAL pid={} sink={} fixture={}",
        std::process::id(),
        trial.sink.name,
        trial.fixture.display()
    );
    let listener = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-listener");
    let codecs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-codecs");
    fs::copy(listener.join("main.js"), trial.fixture.join("main.js"))?;
    fs::copy(codecs.join("main.js"), trial.fixture.join("play.js"))?;
    fs::copy(codecs.join("tone.flac"), trial.fixture.join("tone.flac"))?;
    let mut html = fs::read_to_string(listener.join("index.html"))?;
    html.push_str("<audio id=player src=tone.flac loop></audio><script src=play.js></script>");
    fs::write(trial.fixture.join("index.html"), html)?;
    let default_sink = server(&["get-default-sink"], None)?;
    let default_source = server(&["get-default-source"], None)?;
    anyhow::ensure!(
        process_inputs(&server(&["list", "sink-inputs"], None)?, std::process::id())?.is_empty(),
        "current process already owns native audio"
    );
    anyhow::ensure!(
        !server(&["list", "short", "sinks"], None)?
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(sink.as_str())),
        "cold explicit route must be nonexistent"
    );
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)?;
    let mut renderer = wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
    let options = crate::audio::AudioOptions {
        volume: 50,
        sink: Some(sink.clone()),
        source: Some(format!("{sink}.monitor")),
        ..Default::default()
    };
    options.validate()?;
    let policy = WebAudioPolicy::new(&options, "preview", options.effective_volume("preview"));
    let helper = std::env::var_os("WLR_CEF_HELPER").context("WLR_CEF_HELPER required")?;
    let runtime = std::env::var_os("WLR_CEF_RUNTIME").context("WLR_CEF_RUNTIME required")?;
    let config = policy.configure(
        CefConfig::new(Path::new(&helper), Path::new(&runtime))?
            .with_lifetime(CefLifetime::Bounded(Duration::from_secs(30)))?,
    );
    trial.playback = Some(WebPlayback::launch(
        &config,
        WebAssets::open(&trial.fixture, "index.html")?,
        Viewport::new(128, 128)?,
    )?);
    let proof = (|| -> Result<()> {
        let (playback, page) = trial.playback.as_mut().unwrap();
        policy.attach(playback)?;
        let until = Instant::now() + Duration::from_secs(10);
        let mut cursor = PaintCursor::default();
        let mut attempted = None;
        let mut cold_black = None;
        let wire = loop {
            playback.update()?;
            let snapshot = playback
                .monitor
                .as_ref()
                .context("monitor attached by policy")?
                .snapshot(Instant::now());
            let pcm = playback.pcm.as_ref().context("PCM attached by policy")?;
            let (wire, terminal, discarded) = pcm.status();
            let native_fault = pcm
                .native_snapshot()
                .is_some_and(|native| native.error.is_some() || native.recovery_reason.is_some());
            let unavailable = snapshot.state == SpectrumState::Unavailable
                && playback
                    .monitor
                    .as_ref()
                    .unwrap()
                    .failure_reason()
                    .is_some();
            // status().0 is assigned by submit_packet after a real, validated
            // nonempty PCM payload, not by header discovery or policy attachment.
            if let Some(wire) = wire
                && (terminal || native_fault)
            {
                attempted = Some((wire, terminal, native_fault, discarded));
            }
            if let Some(pixels) = paint(playback, page, &gpu, &mut renderer, &mut cursor)?
                && black(&pixels)
            {
                cold_black = Some(cursor);
            }
            if let Some((wire, terminal, native_fault, discarded)) = attempted
                && unavailable
                && cold_black.is_some()
            {
                anyhow::ensure!(
                    process_inputs(
                        &server(&["list", "sink-inputs"], Some(playback))?,
                        std::process::id()
                    )?
                    .is_empty(),
                    "missing explicit route fell back to another native sink"
                );
                eprintln!(
                    "AD05 cold attempted missing-route terminal={terminal} native_fault={native_fault} discarded={discarded} wire={wire} monitor_generation={} current_pid_native_inputs=0 black_paint={cold_black:?}",
                    snapshot.generation
                );
                break wire;
            }
            anyhow::ensure!(
                Instant::now() < until,
                "missing route never produced actual playback fault and authored black paint"
            );
            std::thread::sleep(playback.update_interval());
        };
        let available = Instant::now();
        trial.sink.load(Some(playback))?;
        let first_monitor = sustained(
            (playback, page),
            &gpu,
            &mut renderer,
            &mut cursor,
            wire,
            available,
            None,
        )?;
        let first_input = own_input(&sink, playback)?;
        let first_native = playback
            .pcm
            .as_ref()
            .and_then(|pcm| pcm.native_snapshot())
            .context("native owner")?
            .generation;
        let before_loss = cursor;
        trial.sink.unload(Some(playback))?;
        let lost = Instant::now();
        let until = lost + Duration::from_secs(5);
        loop {
            playback.update()?;
            live(playback, wire)?;
            let snapshot = playback.monitor.as_ref().unwrap().snapshot(Instant::now());
            if let Some(pixels) = paint(playback, page, &gpu, &mut renderer, &mut cursor)?
                && snapshot.state == SpectrumState::Unavailable
                && playback
                    .monitor
                    .as_ref()
                    .unwrap()
                    .failure_reason()
                    .is_some()
                && snapshot.captured_at.is_none()
                && snapshot.left == [0.; 64]
                && snapshot.right == [0.; 64]
                && cursor.sequence > before_loss.sequence
                && cursor.timestamp > before_loss.timestamp
                && black(&pixels)
            {
                anyhow::ensure!(
                    process_inputs(
                        &server(&["list", "sink-inputs"], Some(playback))?,
                        std::process::id()
                    )?
                    .is_empty(),
                    "route loss fell back to another native sink"
                );
                eprintln!(
                    "AD05 actual monitor Unavailable generation={} newer_black_paint={cursor:?} old_input={first_input} old_native={first_native}",
                    snapshot.generation
                );
                break;
            }
            anyhow::ensure!(
                Instant::now() < until,
                "monitor loss did not reach Unavailable + newer authored black GPU paint"
            );
            std::thread::sleep(playback.update_interval());
        }
        let black_barrier = cursor;
        let recreated = Instant::now();
        trial.sink.load(Some(playback))?;
        let recovered_monitor = sustained(
            (playback, page),
            &gpu,
            &mut renderer,
            &mut cursor,
            wire,
            recreated,
            Some(first_monitor),
        )?;
        let recovered_input = own_input(&sink, playback)?;
        let recovered_native = playback
            .pcm
            .as_ref()
            .and_then(|pcm| pcm.native_snapshot())
            .context("recovered native owner")?
            .generation;
        anyhow::ensure!(
            cursor.sequence > black_barrier.sequence
                && cursor.timestamp > black_barrier.timestamp
                && recovered_input != first_input
                && recovered_native != first_native,
            "recovery reused old native owner or pre-loss image"
        );
        eprintln!(
            "AD05 COMPLETE route={sink} monitor={first_monitor}→{recovered_monitor} native={first_native}→{recovered_native} input={first_input}→{recovered_input} stable_wire={wire} black_barrier={black_barrier:?} final_paint={cursor:?}"
        );
        Ok(())
    })();
    let result = finish(proof, trial.stop());
    let defaults = (|| -> Result<()> {
        anyhow::ensure!(
            server(&["get-default-sink"], None)? == default_sink
                && server(&["get-default-source"], None)? == default_source,
            "default audio devices changed"
        );
        anyhow::ensure!(
            process_inputs(&server(&["list", "sink-inputs"], None)?, std::process::id())?
                .is_empty(),
            "native playback survived explicit retirement"
        );
        Ok(())
    })();
    finish(result, defaults)
}

#[test]
fn route_metadata_census_keeps_current_process_inputs_on_other_sinks() {
    let metadata = "Sink Input #12\n Sink: 8\n application.process.id = \"41\"\nSink Input #13\n Sink: 9\n application.process.id = \"42\"\nSink Input #14\n Sink: 10\n application.process.id = \"41\"\n";
    assert_eq!(
        process_inputs(metadata, 41).unwrap(),
        vec![
            NativeInput { index: 12, sink: 8 },
            NativeInput {
                index: 14,
                sink: 10
            }
        ],
        "fallback routes must remain visible, not be filtered to the expected sink"
    );
}
#[test]
fn route_module_guard_requires_unique_exact_original_arguments() {
    const SINKS: &str = r#"[{"name":"wlr_audio_test_route","owner_module":7}]"#;
    const MODULE: &str = r#"{"name":"module-null-sink","argument":"sink_name=wlr_audio_test_route rate=48000 channels=2"}"#;
    let modules = format!("[{MODULE}]");
    let guard = |sinks: &str, modules: &str, expected| {
        unique_owned_module(sinks, modules, "wlr_audio_test_route", expected, None)
    };
    assert_eq!(guard(SINKS, &modules, Some(7)).unwrap(), 7);
    assert_eq!(guard(SINKS, &modules, None).unwrap(), 7);
    // The installed server's module JSON intentionally has no index field.
    let unrelated = r#"{"name":"module-filter-apply","argument":"filter={\n  key=one\n  other={two}\n}\n1\tmodule-example\tx=y\t0"}"#;
    assert_eq!(
        guard(SINKS, &format!("[{unrelated},{MODULE}]"), Some(7)).unwrap(),
        7
    );
    let quoted_fake = r#"{"name":"module-filter-apply","argument":"filter='text\n7\tmodule-null-sink\tsink_name=wlr_audio_test_route rate=48000 channels=2\t0\n'"}"#;
    for changed in [
        modules.replace("channels=2", "channels=2 sink_name=other"),
        modules.replace("channels=2", "channels=2 rate=96000"),
        modules.replace("channels=2", "channels=2 channels=2"),
        modules.replace("rate=48000 channels=2", "channels=2 rate=48000"),
        modules.replace("rate=48000 channels=2", r"rate=48000\nchannels=2"),
        modules.replace("rate=48000 channels=2", r"rate=48000\rchannels=2"),
        format!("[{MODULE},{MODULE}]"),
        format!("[{MODULE},{quoted_fake}]"),
        format!("[{quoted_fake}]"),
    ] {
        assert!(
            guard(SINKS, &changed, Some(7)).is_err(),
            "verify accepted {changed:?}"
        );
        assert!(
            guard(SINKS, &changed, None).is_err(),
            "adoption accepted {changed:?}"
        );
    }
    for sinks in [
        "[]".to_owned(),
        SINKS.replace(",\"owner_module\":7", ""),
        SINKS.replace("\"owner_module\":7", "\"owner_module\":\"7\""),
        SINKS.replace("\"owner_module\":7", "\"owner_module\":true"),
        format!(
            "[{},{}]",
            &SINKS[1..SINKS.len() - 1],
            &SINKS[1..SINKS.len() - 1]
        ),
    ] {
        assert!(
            guard(&sinks, &modules, Some(7)).is_err(),
            "verify accepted {sinks:?}"
        );
        assert!(
            guard(&sinks, &modules, None).is_err(),
            "adoption accepted {sinks:?}"
        );
    }
    let changed_owner = SINKS.replace("owner_module\":7", "owner_module\":8");
    assert!(guard(&changed_owner, &modules, Some(7)).is_err());
    assert_eq!(
        guard(&changed_owner, &modules, None).unwrap(),
        8,
        "adoption derives identity from the actual sink owner"
    );
}

#[test]
fn route_gpu_oracle_rejects_silence_swapped_and_cross_channel_bars() {
    let mut pixels = vec![0; 128 * 128 * 4];
    assert!(black(&pixels));
    assert!(!bars(&pixels));
    for row in 112..128 {
        pixels[(row * 128 + 16) * 4] = 255;
    }
    for row in 96..128 {
        pixels[(row * 128 + 100) * 4 + 2] = 255;
    }
    assert!(bars(&pixels));
    pixels[(127 * 128 + 36) * 4] = 255;
    pixels[(126 * 128 + 36) * 4] = 255;
    assert!(!bars(&pixels));
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    assert!(!bars(&pixels));
}
#[test]
fn route_fresh_windows_require_unique_half_second_and_reset_on_loss() {
    let start = Instant::now();
    let mut windows = FreshWindows::default();
    let mut snapshot = SpectrumSnapshot::zero(SpectrumState::Fresh, 1);
    snapshot.captured_at = Some(start);
    snapshot.sequence = 1;
    assert!(!windows.observe(&snapshot, true));
    snapshot.captured_at = Some(start + Duration::from_secs(1));
    assert!(
        !windows.observe(&snapshot, true),
        "replayed sequence cannot extend proof"
    );
    for sequence in 2..=5 {
        snapshot.sequence = sequence;
        snapshot.captured_at = Some(start + Duration::from_millis(sequence * 80));
        assert!(!windows.observe(&snapshot, true));
    }
    snapshot.sequence = 6;
    snapshot.captured_at = Some(start + Duration::from_millis(500));
    assert!(windows.observe(&snapshot, true));
    assert!(!windows.observe(&snapshot, false));
    snapshot.generation = 2;
    snapshot.sequence = 1;
    assert!(!windows.observe(&snapshot, true));
    assert_eq!(windows.count, 1);
}
