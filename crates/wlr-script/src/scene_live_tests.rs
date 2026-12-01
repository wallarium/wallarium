#[cfg(target_os = "linux")]
use std::{cell::Cell, sync::mpsc};

use wlr_script_protocol::MAX_SCENE_VALUE;

use super::*;
use crate::{Binding, CreatedLayer, LayerChanges, LayerInit, LayerKind, ProgramInit, ScriptValue};

fn layer(origin: Option<[f64; 3]>) -> LayerOutcome {
    LayerOutcome {
        created: None,
        destroyed: false,
        changes: LayerChanges {
            origin,
            ..LayerChanges::default()
        },
    }
}

fn authored_layer(i: usize, kind: LayerKind) -> LayerInit {
    LayerInit {
        name: format!("layer {i}"),
        kind,
        origin: [100.0, 50.0, 0.0],
        scale: [1.0; 3],
        angles: [0.0; 3],
        alpha: 1.0,
        color: [1.0; 3],
        visible: true,
        text: (kind == LayerKind::Text).then(|| "init".into()),
        pointsize: (kind == LayerKind::Text).then_some(32.0),
        parallax_depth: [1.0, 1.0],
        alignment: "center".into(),
        effects: Vec::new(),
        parent: None,
        texture_animation: None,
        sound: None,
        solid: None,
    }
}
fn program(layer: usize, binding: Binding, value: ScriptValue, source: &str) -> ProgramInit {
    ProgramInit {
        layer: u32::try_from(layer).unwrap(),
        property: format!("objects/{layer}/test"),
        binding,
        value,
        source: source.into(),
        properties: serde_json::Map::new(),
        effect: None,
    }
}
fn scene(layers: Vec<LayerInit>, programs: Vec<ProgramInit>) -> SceneSetup {
    SceneSetup {
        canvas: [1920.0, 1080.0],
        epoch_millis: 0,
        seed: 1,
        layers,
        programs,
        user_properties: serde_json::Map::new(),
    }
}

fn setup(layers: usize) -> SceneSetup {
    scene(
        (0..layers)
            .map(|i| authored_layer(i, LayerKind::Image))
            .collect(),
        vec![program(
            0,
            Binding::Detached,
            ScriptValue::Bool(true),
            "export function init() {}",
        )],
    )
}

fn outcome(layers: Vec<LayerOutcome>) -> SceneOutcome {
    let order = (0..layers.len() as u32).collect();
    SceneOutcome {
        layers,
        order,
        programs: vec![ProgramOutcome {
            live: true,
            value: None,
        }],
        diagnostics: Vec::new(),
    }
}

#[test]
fn first_delta_is_complete_and_later_deltas_carry_only_changes() {
    let first = outcome(vec![layer(None), layer(None)]);
    let full = SceneDelta::between(None, &first);
    assert_eq!(full.layers.len(), 2);
    assert!(full.order.is_some() && full.diagnostics.is_some());
    let mut state = SceneState::initial(full, &setup(2)).unwrap();
    assert_eq!(state.outcome(), &first);

    let unchanged = SceneDelta::between(Some(&first), &first);
    assert!(unchanged.is_empty());

    let mut second = first.clone();
    second.layers[1] = layer(Some([1.0, 2.0, 3.0]));
    let delta = SceneDelta::between(Some(&first), &second);
    assert_eq!(delta.layers, vec![(1, layer(Some([1.0, 2.0, 3.0])))]);
    let effect = state.apply(delta).unwrap();
    assert_eq!(effect.layers, vec![1]);
    assert!(!effect.structural);
    assert_eq!(state.outcome(), &second);
}

#[test]
fn created_layers_and_order_changes_are_structural() {
    let first = outcome(vec![layer(None)]);
    let mut state = SceneState::initial(SceneDelta::between(None, &first), &setup(1)).unwrap();
    let mut grown = first.clone();
    grown.layers.push(LayerOutcome {
        created: Some(CreatedLayer {
            asset: "models/bar.json".into(),
            workshop: None,
            template: None,
        }),
        destroyed: false,
        changes: LayerChanges::default(),
    });
    grown.order = vec![1, 0];
    let effect = state
        .apply(SceneDelta::between(Some(&first), &grown))
        .unwrap();
    assert!(effect.structural);
    assert_eq!(state.outcome(), &grown);
}

#[test]
fn invalid_deltas_leave_the_state_unchanged() {
    let first = outcome(vec![layer(None)]);
    let mut state = SceneState::initial(SceneDelta::between(None, &first), &setup(1)).unwrap();
    let gap = SceneDelta {
        layers: vec![(5, layer(None))],
        ..SceneDelta::default()
    };
    assert!(state.apply(gap).is_err());
    let nonfinite = SceneDelta {
        layers: vec![(0, layer(Some([f64::NAN, 0.0, 0.0])))],
        ..SceneDelta::default()
    };
    assert!(state.apply(nonfinite).is_err());
    let destroyed_authored = SceneDelta {
        layers: vec![(
            0,
            LayerOutcome {
                created: None,
                destroyed: true,
                changes: LayerChanges::default(),
            },
        )],
        order: Some(Vec::new()),
        ..SceneDelta::default()
    };
    assert!(state.apply(destroyed_authored).is_err());
    assert_eq!(state.outcome(), &first);
}

#[test]
fn invalid_pointsize_deltas_are_refused_without_updating_the_state() {
    let mut first = outcome(vec![layer(None)]);
    first.layers[0].changes.pointsize = Some(MAX_SCENE_VALUE);
    let mut setup = setup(1);
    setup.layers[0] = authored_layer(0, LayerKind::Text);
    let mut state = SceneState::initial(SceneDelta::between(None, &first), &setup).unwrap();
    for value in [0.0, -1.0, f64::NAN, f64::INFINITY, MAX_SCENE_VALUE + 1.0] {
        let mut changed = layer(None);
        changed.changes.pointsize = Some(value);
        let delta = SceneDelta {
            layers: vec![(0, changed)],
            ..SceneDelta::default()
        };
        assert_eq!(
            state.apply(delta),
            Err(SceneError::Invalid("layer pointsize")),
            "pointsize {value}"
        );
        assert_eq!(state.outcome(), &first);
    }
}

#[test]
fn incomplete_first_delta_is_refused() {
    let first = outcome(vec![layer(None)]);
    let mut partial = SceneDelta::between(None, &first);
    partial.order = None;
    assert!(SceneState::initial(partial, &setup(1)).is_err());
}

#[test]
fn appended_diagnostics_are_reported_once() {
    let first = outcome(vec![layer(None)]);
    let mut state = SceneState::initial(SceneDelta::between(None, &first), &setup(1)).unwrap();
    let mut noisy = first.clone();
    noisy.diagnostics = vec!["module 0 threw".into()];
    let effect = state
        .apply(SceneDelta::between(Some(&first), &noisy))
        .unwrap();
    assert_eq!(effect.diagnostics, vec!["module 0 threw".to_owned()]);
    let effect = state
        .apply(SceneDelta::between(Some(&noisy), &noisy))
        .unwrap();
    assert!(effect.diagnostics.is_empty());
}

#[cfg(target_os = "linux")]
std::thread_local! {
    // Installed on the retiring thread and moved into the reaper callback.
    pub(super) static RETIRE_DIAGNOSTIC_SENDER: Cell<Option<mpsc::Sender<Option<String>>>> =
        const { Cell::new(None) };
}

#[cfg(target_os = "linux")]
#[test]
fn retire_reports_unconfirmed_group_shutdown_once() {
    use std::time::Duration;

    let setup = SceneSetup {
        canvas: [1.0, 1.0],
        epoch_millis: 0,
        seed: 1,
        layers: Vec::new(),
        programs: Vec::new(),
        user_properties: serde_json::Map::new(),
    };
    let reason_prefix = "simulated group signal failure\n";
    let bounded_reason = format!("{reason_prefix}{}", "é".repeat(512 - reason_prefix.len()));
    let reason = format!("{bounded_reason}text beyond the limit");

    for failure in [Some(reason.as_str()), None] {
        let mut worker = SceneLiveWorker::spawn(Path::new("/bin/true"), &setup, ScriptZone::Utc)
            .expect("spawn scene worker fixture");
        let child = worker.child.as_mut().expect("worker owns the child");
        let pid = child.id();
        if let Some(reason) = failure {
            child.simulate_group_signal_failure(reason);
        }

        let (send, receive) = mpsc::channel();
        RETIRE_DIAGNOSTIC_SENDER.set(Some(send));
        let deadline = Instant::now() + Duration::from_secs(5);
        worker.retire(SceneWorkerError::Timeout);
        let message = receive
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("retirement callback reports the diagnostic decision");
        let expected = failure.map(|_| {
            format!(
                "scene worker: process group shutdown unconfirmed (pid/pgid {pid}): {bounded_reason:?}"
            )
        });
        assert_eq!(message, expected, "unexpected diagnostic for child {pid}");
        assert_eq!(
            receive.recv_timeout(deadline.saturating_duration_since(Instant::now())),
            Err(mpsc::RecvTimeoutError::Disconnected),
            "retirement callback should report exactly once for child {pid}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn tick_writes_the_request_before_the_first_poll() {
    use std::{fs, path::PathBuf, thread, time::Duration};

    use rustix::{
        io::Errno,
        process::{Pid, WaitId, WaitIdOptions, waitid},
    };

    struct BarrierDir(PathBuf);

    impl Drop for BarrierDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let dir = std::env::temp_dir().join(format!(
        "wlr-script-tick-write-{}-{:?}",
        std::process::id(),
        Instant::now()
    ));
    fs::create_dir(&dir).expect("create barrier directory");
    let dir = BarrierDir(dir);
    let marker = dir.0.join("received");
    let script = r#"
        /usr/bin/head -c 1 > "$1/received" || exit 1
        while [ -d "$1" ] && [ ! -f "$1/release" ]; do
            /usr/bin/sleep 0.01 || exit 1
        done
    "#;
    let mut child = Supervised::spawn_piped(
        Command::new("/bin/sh")
            .args(["-c", script, "tick-child"])
            .arg(&dir.0),
        &super::super::worker::LIVE_PROFILE,
    )
    .expect("spawn child waiting for a tick");
    child
        .set_pipes_nonblocking()
        .expect("set nonblocking pipes");
    let pid = Pid::from_raw(i32::try_from(child.id()).expect("PID fits in i32"))
        .expect("child has a valid PID");
    let mut worker = SceneLiveWorker {
        child: Some(child),
        state: State::Idle,
        request: Vec::new(),
        written: 0,
        response: Vec::new(),
        sent: Instant::now(),
        fault: None,
    };
    let tick_result = worker.tick(&SceneTick {
        runtime: 0.0,
        frametime: 0.0,
        epoch_millis: 0,
        cursor: None,
        cursor_down: false,
        cursor_events: Vec::new(),
        media_events: Vec::new(),
        audio: None,
        sound_ended: Vec::new(),
    });

    // The shell opens the marker before reading stdin. Its byte proves that the read happened.
    let received_tick = || fs::metadata(&marker).is_ok_and(|metadata| metadata.len() == 1);
    let receive_by = Instant::now() + Duration::from_secs(5);
    while tick_result.is_ok() && Instant::now() < receive_by && !received_tick() {
        thread::sleep(Duration::from_millis(5));
    }
    let received_before_poll = received_tick();

    let release = fs::write(dir.0.join("release"), []);
    if release.is_ok()
        && let Some(child) = worker.child.as_mut()
    {
        child.skip_group_kill_for_test();
    }
    worker.retire(SceneWorkerError::Timeout);
    let reaped_by = Instant::now() + Duration::from_secs(5);
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        match waitid(WaitId::Pid(pid), options) {
            Err(Errno::CHILD) => break,
            Ok(_) | Err(Errno::INTR) if Instant::now() < reaped_by => {
                thread::sleep(Duration::from_millis(5));
            }
            result => panic!("background reaper did not reap child {pid:?}: {result:?}"),
        }
    }
    release.expect("release the child");
    tick_result.expect("queue the tick");
    assert!(
        received_before_poll,
        "child never received a byte from tick"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn broken_pipe_faults_without_frame_thread_wait() {
    use std::{
        fs,
        path::PathBuf,
        sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    use rustix::{
        io::Errno,
        process::{Pid, WaitId, WaitIdOptions, waitid},
    };

    struct BarrierDir(PathBuf);

    impl Drop for BarrierDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let dir = std::env::temp_dir().join(format!(
        "wlr-script-broken-pipe-{}-{:?}",
        std::process::id(),
        Instant::now()
    ));
    fs::create_dir(&dir).expect("create barrier directory");
    let dir = BarrierDir(dir);
    let barrier = dir.0.join("release");
    // A removed directory also releases the child if the test unwinds.
    let script = r#"
        exec 0<&-
        printf r
        while [ -d "$1" ] && [ ! -f "$1/release" ]; do
            /usr/bin/sleep 0.01 || exit 1
        done
    "#;
    let mut child = Supervised::spawn_piped(
        Command::new("/bin/sh")
            .args(["-c", script, "barrier-child"])
            .arg(&dir.0),
        &super::super::worker::LIVE_PROFILE,
    )
    .expect("spawn child with a barrier");
    child
        .set_pipes_nonblocking()
        .expect("set nonblocking pipes");
    let stdout = child.stdout_mut().expect("child has a stdout pipe");
    let ready_by = Instant::now() + Duration::from_secs(5);
    let mut ready = [0];
    loop {
        match stdout.read(&mut ready) {
            Ok(1) => break,
            Err(error) if would_block(&error) && Instant::now() < ready_by => {
                thread::sleep(Duration::from_millis(5));
            }
            result => panic!("child did not signal readiness: {result:?}"),
        }
    }
    assert_eq!(ready, *b"r", "child closed stdin before signalling");

    let pid = Pid::from_raw(i32::try_from(child.id()).expect("PID fits in i32"))
        .expect("child has a valid PID");
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    let observe_child = || waitid(WaitId::Pid(pid), options);
    let tick = SceneTick {
        runtime: 0.0,
        frametime: 0.0,
        epoch_millis: 0,
        cursor: None,
        cursor_down: false,
        cursor_events: Vec::new(),
        media_events: Vec::new(),
        audio: None,
        sound_ended: Vec::new(),
    };

    let released = AtomicBool::new(false);
    let (cancel_watchdog, cancelled) = mpsc::channel();
    let worker = thread::scope(|scope| {
        let barrier = &barrier;
        let released = &released;
        let watchdog = scope.spawn(move || {
            if cancelled.recv_timeout(Duration::from_secs(3)).is_err() {
                // Publish the flag before the child can observe the release.
                released.store(true, Ordering::Release);
                fs::write(barrier, []).expect("watchdog releases the child");
            }
        });

        child.skip_group_kill_for_test();
        let mut worker = SceneLiveWorker {
            child: Some(child),
            state: State::Idle,
            request: Vec::new(),
            written: 0,
            response: Vec::new(),
            sent: Instant::now(),
            fault: None,
        };
        let error = worker.tick(&tick).expect_err("stdin is closed");
        assert!(
            !released.load(Ordering::Acquire),
            "tick waited for the watchdog to release the child"
        );
        assert_eq!(error, SceneWorkerError::Protocol);
        let status = observe_child();
        assert!(
            matches!(status, Ok(None)),
            "child is still alive: {status:?}"
        );

        assert_eq!(worker.poll().expect_err("poll reports the fault"), error);
        assert_eq!(
            worker.tick(&tick).expect_err("tick reports the fault"),
            error
        );
        worker.retire(SceneWorkerError::Timeout);
        assert_eq!(worker.poll().expect_err("the first fault is saved"), error);
        assert!(
            !released.load(Ordering::Acquire),
            "a repeated call waited for the watchdog to release the child"
        );

        fs::write(barrier, []).expect("release the child");
        let _ = cancel_watchdog.send(());
        watchdog.join().expect("watchdog finished");
        worker
    });

    let reaped_by = Instant::now() + Duration::from_secs(5);
    loop {
        match observe_child() {
            Err(Errno::CHILD) => break,
            Ok(_) | Err(Errno::INTR) if Instant::now() < reaped_by => {
                thread::sleep(Duration::from_millis(5));
            }
            result => panic!("background reaper did not reap child {pid:?}: {result:?}"),
        }
    }
    drop(worker);
}

/// Host cost of one live tick (`SceneState::apply`) by layer count, with the
/// clone and the whole-outcome check separately. Run with an optimized build:
/// `cargo test --release -p wlr-script --lib scene_tick_cost -- --ignored --nocapture`.
#[test]
#[ignore = "measurement, prints timings"]
fn scene_tick_cost() {
    use std::hint::black_box;
    // Sparse: what corpus scenes look like (most layers untouched by scripts,
    // every eighth carries origin and alpha). Dense: every layer carries text,
    // alignment and two effect changes (heap data in every clone).
    let sparse = |i: usize| LayerOutcome {
        created: None,
        destroyed: false,
        changes: if i.is_multiple_of(8) {
            LayerChanges {
                origin: Some([i as f64, 1.0, 0.0]),
                alpha: Some(0.5),
                ..LayerChanges::default()
            }
        } else {
            LayerChanges::default()
        },
    };
    let dense = |i: usize| LayerOutcome {
        created: None,
        destroyed: false,
        changes: LayerChanges {
            origin: Some([i as f64, 1.0, 0.0]),
            scale: Some([1.0; 3]),
            alpha: Some(0.5),
            text: Some(format!("label {i}")),
            alignment: Some("center".into()),
            effects: vec![
                crate::EffectChange {
                    index: 0,
                    visible: true,
                },
                crate::EffectChange {
                    index: 3,
                    visible: false,
                },
            ],
            ..LayerChanges::default()
        },
    };
    // Corpus: the largest scripted corpus scene (workshop 3122339805, 190
    // layers) has scripted text on 35 layers, visibility on 10, origin on 3.
    let corpus = |i: usize| LayerOutcome {
        created: None,
        destroyed: false,
        changes: LayerChanges {
            text: i
                .is_multiple_of(5)
                .then(|| format!("{:02}:{:02}", i % 24, i % 60)),
            visible: (i % 5 == 1 && i % 19 == 1).then_some(true),
            origin: (i % 61 == 2).then_some([1.0, 2.0, 0.0]),
            ..LayerChanges::default()
        },
    };
    println!("layers kind   apply_ns clone_ns validate_ns between_ns");
    for (kind, make) in [
        ("sparse", &sparse as &dyn Fn(usize) -> LayerOutcome),
        ("corpus", &corpus),
        ("dense ", &dense),
    ] {
        for n in [10usize, 100, 190, 1000, 4096] {
            let first = outcome((0..n).map(make).collect());
            let mut setup = setup(n);
            for (i, outcome) in first.layers.iter().enumerate() {
                if outcome.changes.text.is_some() {
                    setup.layers[i] = authored_layer(i, LayerKind::Text);
                }
            }
            let authored: Vec<_> = setup.layers.iter().map(AuthoredLayer::of).collect();
            let mut state = SceneState::initial(SceneDelta::between(None, &first), &setup).unwrap();
            // A typical tick: one layer moved.
            let mut next = first.clone();
            next.layers[n / 2].changes.origin = Some([7.0, 7.0, 7.0]);
            let delta = SceneDelta::between(Some(&first), &next);
            assert_eq!(delta.layers.len(), 1);
            let apply = median_ns(|| {
                black_box(state.apply(black_box(delta.clone())).unwrap());
            });
            let delta_alone = median_ns(|| {
                black_box(black_box(&delta).clone());
            });
            let clone = median_ns(|| {
                black_box(black_box(&next).clone());
            });
            let validate = median_ns(|| {
                crate::scene::validate_outcome(black_box(&next), &authored, setup.programs.len())
                    .unwrap();
            });
            let between = median_ns(|| {
                black_box(SceneDelta::between(
                    Some(black_box(&first)),
                    black_box(&next),
                ));
            });
            println!(
                "{n:6} {kind} {:9.0} {clone:8.0} {validate:11.0} {between:10.0}",
                apply - delta_alone
            );
        }
    }
}

/// Per-call median over 101 batches of about 2 ms each, in nanoseconds.
fn median_ns(mut f: impl FnMut()) -> f64 {
    let start = Instant::now();
    let mut calls = 0u32;
    while start.elapsed().as_micros() < 2_000 {
        f();
        calls += 1;
    }
    let mut samples: Vec<f64> = (0..101)
        .map(|_| {
            let start = Instant::now();
            for _ in 0..calls {
                f();
            }
            start.elapsed().as_secs_f64() * 1e9 / f64::from(calls)
        })
        .collect();
    samples.sort_by(f64::total_cmp);
    samples[50]
}

/// Child cost of one live tick (what `run_scene_live_stdio` does per request),
/// before and after decision `scenescript/incremental-result`: `SceneVm::tick`,
/// then either the full `outcome` + `between` or `delta`, then encoding the
/// reply. Two VMs from one setup, 301 ticks each.
/// `cargo test --release -p wlr-script --lib scene_child_tick_cost -- --ignored --nocapture`.
#[test]
#[ignore = "measurement, prints timings"]
fn scene_child_tick_cost() {
    use std::hint::black_box;

    const MOVING: &str =
        "export function update(value) { return new Vec3(engine.runtime % 100, 0, 0); }";
    const STILL: &str = "export function update(value) { return value; }";
    const LABEL: &str = "export function update(value) { return 'static label'; }";
    const SHOWN: &str = "export function update(value) { return true; }";

    let origin = ScriptValue::Vec3([100.0, 50.0, 0.0]);
    // Uniform: image layers, one origin program on layer 0 (moving or still).
    // Corpus: like workshop 3122339805 (190 layers: 100 text, 90 image; text
    // programs on 35 layers, visibility on 10, origin on 3, one of which moves).
    let uniform = |n: usize, moves: bool| {
        scene(
            (0..n)
                .map(|i| authored_layer(i, LayerKind::Image))
                .collect(),
            vec![program(
                0,
                Binding::Origin,
                origin.clone(),
                if moves { MOVING } else { STILL },
            )],
        )
    };
    let corpus = |moves: bool| {
        let kind = |i| {
            if i < 100 {
                LayerKind::Text
            } else {
                LayerKind::Image
            }
        };
        let mut programs: Vec<_> = (0..35)
            .map(|i| program(i, Binding::Text, ScriptValue::Text("init".into()), LABEL))
            .collect();
        programs.extend(
            (100..110).map(|i| program(i, Binding::Visible, ScriptValue::Bool(true), SHOWN)),
        );
        programs.extend((110..113).map(|i| {
            let source = if moves && i == 110 { MOVING } else { STILL };
            program(i, Binding::Origin, origin.clone(), source)
        }));
        scene(
            (0..190).map(|i| authored_layer(i, kind(i))).collect(),
            programs,
        )
    };
    let mut cases: Vec<(String, SceneSetup, bool)> = Vec::new();
    for n in [10usize, 13, 100, 1000, 4096] {
        for moves in [true, false] {
            cases.push((format!("{n:6} uniform"), uniform(n, moves), moves));
        }
    }
    for moves in [true, false] {
        cases.push(("   190 corpus ".into(), corpus(moves), moves));
    }
    // Per call: (tick, report) in ns, 301 calls; the report is the full
    // outcome + `between` (the path before decision
    // `scenescript/incremental-result`) or `delta`, plus encoding the reply.
    fn steps(setup: &SceneSetup, full: bool) -> Vec<(f64, f64)> {
        let mut vm = SceneVm::prepare(setup, SceneLimits::default()).unwrap();
        let mut previous = vm.outcome().unwrap();
        if !full {
            vm.delta().unwrap();
        }
        (1..=301u32)
            .map(|frame| {
                let tick = SceneTick {
                    runtime: f64::from(frame) / 30.0,
                    frametime: 1.0 / 30.0,
                    epoch_millis: u64::from(frame) * 33,
                    cursor: None,
                    cursor_down: false,
                    cursor_events: Vec::new(),
                    media_events: Vec::new(),
                    audio: None,
                    sound_ended: Vec::new(),
                };
                let start = Instant::now();
                vm.tick(&tick).unwrap();
                let ticked = Instant::now();
                let delta = if full {
                    let outcome = vm.outcome().unwrap();
                    let delta = SceneDelta::between(Some(&previous), &outcome);
                    previous = outcome;
                    delta
                } else {
                    vm.delta().unwrap()
                };
                black_box(serde_json::to_vec(&Reply::Delta(delta)).unwrap());
                let done = Instant::now();
                (
                    (ticked - start).as_secs_f64() * 1e9,
                    (done - ticked).as_secs_f64() * 1e9,
                )
            })
            .collect()
    }
    fn median(mut values: Vec<f64>) -> f64 {
        values.sort_by(f64::total_cmp);
        values[values.len() / 2]
    }
    println!(
        "layers kind    changed | full: step_ns report_ns | delta: step_ns report_ns mean_step_ns | tick_ns"
    );
    for (name, setup, moves) in cases {
        let full = steps(&setup, true);
        let delta = steps(&setup, false);
        let step = |s: &[(f64, f64)]| median(s.iter().map(|(t, r)| t + r).collect());
        let report = |s: &[(f64, f64)]| median(s.iter().map(|(_, r)| *r).collect());
        let mean = delta.iter().map(|(t, r)| t + r).sum::<f64>() / delta.len() as f64;
        println!(
            "{name} {:>7} | {:10.0} {:9.0} | {:10.0} {:9.0} {mean:12.0} | {:7.0}",
            if moves { "one" } else { "none" },
            step(&full),
            report(&full),
            step(&delta),
            report(&delta),
            median(delta.iter().map(|(t, _)| *t).collect()),
        );
    }
}
