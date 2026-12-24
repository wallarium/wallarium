//! Unit checks of the control server pieces that need no socket: stage mapping,
//! wire conversion of stored assignments, error classification, the hub.

use super::*;
use anyhow::Context as _;

#[test]
fn a_full_inspect_pool_is_busy() {
    let inspect = || protocol::Inspect {
        kind: protocol::ProjectKind::Scene,
        title: None,
        verdict: protocol::Verdict::Supported {},
        properties: Vec::new(),
        preset: None,
        capabilities: protocol::WallpaperCapabilities {
            playback_rate: protocol::PlaybackRateSupport::Supported {
                min: 0.25,
                max: 4.0,
                step: 0.01,
            },
            audio: protocol::Support::Supported {},
            audio_reactive: protocol::Support::Supported {},
            pointer: protocol::Support::Supported {},
            shared: protocol::SharedSupport::Supported {},
            fit: protocol::FitSupport::Supported {
                modes: vec![protocol::Fit::Cover],
            },
        },
    };
    let counter = Arc::new(AtomicUsize::new(0));
    let inspect_wait = Duration::from_secs(10);
    let sync_wait = Duration::from_secs(2);
    thread::scope(|scope| {
        let (started, starts) = mpsc::channel();
        let mut releases = Vec::new();
        let mut requests = Vec::new();
        for _ in 0..MAX_INSPECT_THREADS {
            let (release, released) = mpsc::channel::<()>();
            let started = started.clone();
            let counter = Arc::clone(&counter);
            requests.push(scope.spawn(move || {
                run_inspect(&counter, inspect_wait, move || {
                    started.send(()).unwrap();
                    let _ = released.recv();
                    Ok(inspect())
                })
            }));
            releases.push(release);
            starts.recv_timeout(sync_wait).expect("inspect job started");
        }

        let (called, calls) = mpsc::channel();
        let error = run_inspect(&counter, sync_wait, move || {
            called.send(()).unwrap();
            Ok(inspect())
        })
        .expect_err("inspect at capacity must be refused");
        assert_eq!(error.code, ErrorCode::Busy);
        assert_eq!(
            calls.try_recv(),
            Err(mpsc::TryRecvError::Disconnected),
            "the refused job must be dropped without running"
        );

        releases.pop().unwrap().send(()).unwrap();
        requests.pop().unwrap().join().unwrap().unwrap();
        assert_eq!(counter.load(Ordering::Acquire), MAX_INSPECT_THREADS - 1);
        let response = run_inspect(&counter, sync_wait, move || Ok(inspect())).unwrap();
        assert_eq!(response.kind, protocol::ProjectKind::Scene);

        drop(releases);
        for request in requests {
            request.join().unwrap().unwrap();
        }
    });
}

#[cfg(target_os = "linux")]
fn inspect_fixture() -> (tempfile::TempDir, PathBuf) {
    kind_fixture("scene", "scene.json")
}

/// A project of `kind` titled "Page" whose entry `file` exists.
#[cfg(target_os = "linux")]
fn kind_fixture(kind: &str, file: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(
        project.join("project.json"),
        serde_json::to_vec(&json!({
            "type": kind, "file": file, "title": "Page",
            "general": {"properties": {"showclock": {"type": "bool", "value": false}}}
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(project.join(file), b"{}").unwrap();
    (dir, project)
}

#[cfg(target_os = "linux")]
#[test]
fn video_and_web_inspects_start_no_admission_child() {
    for (kind, file, expected) in [
        ("video", "clip.mp4", protocol::ProjectKind::Video),
        ("web", "index.html", protocol::ProjectKind::Web),
    ] {
        let (dir, project) = kind_fixture(kind, file);
        let marker = dir.path().join("admission.ran");
        let admission = Launcher::scripted(
            dir.path(),
            r#"touch "$script.ran"
echo '{"type":"unsupported","code":"unsupported-content","reason":"stub"}'"#,
        );
        let response = inspect_within(
            inspect_project(&project),
            &Arc::new(AtomicUsize::new(0)),
            &admission,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(response.kind, expected, "{kind}");
        assert_eq!(response.verdict, protocol::Verdict::Supported {}, "{kind}");
        assert!(
            !marker.exists(),
            "{kind} inspect started the admission child"
        );
    }
}

#[cfg(target_os = "linux")]
fn inspect_project(project: &Path) -> Subject {
    Subject::Project {
        project: project.to_owned(),
        dependencies: Vec::new(),
        assets: None,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn inspect_verdict_comes_from_the_admission_child() {
    let (dir, project) = inspect_fixture();
    let admission = Launcher::scripted(
        dir.path(),
        r#"echo "$@" > "$script.args"
echo '{"type":"unsupported","code":"unsupported-content","reason":"stub"}'"#,
    );
    let counter = Arc::new(AtomicUsize::new(0));
    let response = inspect_within(
        inspect_project(&project),
        &counter,
        &admission,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(
        response.verdict,
        protocol::Verdict::Unsupported {
            code: "unsupported-content".into(),
            reason: "stub".into(),
        },
    );
    assert_eq!(response.title.as_deref(), Some("Page"));
    let args = std::fs::read_to_string(dir.path().join("admission.args")).unwrap();
    assert!(args.starts_with(&format!("inspect --verdict {}", project.display())));
}

#[cfg(target_os = "linux")]
#[test]
fn assignment_admission_uses_project_dependencies_and_assets() {
    let (dir, project) = inspect_fixture();
    let assets = dir.path().join("assets");
    let preset = dir.path().join("preset");
    std::fs::create_dir(&assets).unwrap();
    std::fs::create_dir(&preset).unwrap();
    std::fs::write(
        preset.join("project.json"),
        br#"{"dependency":"base","preset":{"showclock":false}}"#,
    )
    .unwrap();
    let assignment = Assignment::parse(&json!({
        "output":"DP-1", "project":project, "dependencies":[["base",project]],
        "assets":assets, "preset":preset,
        "properties":{"showclock":{"type":"bool","value":true}}
    }))
    .unwrap();
    let admission = Launcher::scripted(
        dir.path(),
        r#"printf '%s\n' "$@" > "$script.args"
echo '{"type":"supported"}'"#,
    );
    let response = inspect_within(
        Subject::Assignment(Box::new(assignment)),
        &Arc::new(AtomicUsize::new(0)),
        &admission,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(response.verdict, protocol::Verdict::Supported {});
    assert_eq!(response.preset.as_deref(), Some(preset.as_path()));
    assert_eq!(
        response.properties[0].source,
        Some(protocol::ValueSource::User)
    );
    assert_eq!(
        response.properties[0].value,
        Some(protocol::PropertyValue::Bool(true))
    );
    let args = std::fs::read_to_string(dir.path().join("admission.args")).unwrap();
    assert_eq!(
        args,
        format!(
            "inspect\n--verdict\n{}\n--dependency\nbase={}\n--assets\n{}\n",
            project.display(),
            project.display(),
            assets.display(),
        )
    );
}

#[cfg(target_os = "linux")]
#[test]
fn inspect_admission_child_is_killed_at_the_deadline() {
    let (dir, project) = inspect_fixture();
    let admission = Launcher::scripted(dir.path(), "echo $$ > \"$script.pid\"\nexec /bin/sleep 30");
    let counter = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();
    let error = inspect_within(
        inspect_project(&project),
        &counter,
        &admission,
        Duration::from_millis(300),
    )
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::DeadlineExceeded);
    let deadline = started + Duration::from_secs(2);
    assert!(
        Instant::now() < deadline,
        "inspect exceeded its reply deadline"
    );
    while counter.load(Ordering::Acquire) != 0 {
        assert!(
            Instant::now() < deadline,
            "timed-out admission still holds its inspect slot"
        );
        thread::sleep(Duration::from_millis(1));
    }
    let pid = std::fs::read_to_string(dir.path().join("admission.pid")).unwrap();
    let pid = pid.trim().parse::<u32>().unwrap();
    assert!(!Path::new("/proc").join(pid.to_string()).exists());
}

#[cfg(target_os = "linux")]
#[test]
fn failed_admission_child_is_preflight_failed() {
    let (dir, project) = inspect_fixture();
    let counter = Arc::new(AtomicUsize::new(0));
    for (script, message) in [
        ("exit 3", "exited with"),
        ("exit 0", "printed no verdict"),
        ("echo not-json", "printed no valid verdict"),
        // Far beyond the pipe buffer plus the limit: the child must still exit.
        ("head -c 1048576 /dev/zero", "verdict exceeds 64 KiB"),
    ] {
        let admission = Launcher::scripted(dir.path(), script);
        let error = inspect_within(
            inspect_project(&project),
            &counter,
            &admission,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::PreflightFailed, "{script}");
        assert!(error.message.contains(message), "{script}: {error:?}");
    }
}

#[test]
fn worker_stages_map_to_wire_stages() {
    for (stage, expected) in [
        (None, protocol::Stage::Stopped),
        (Some(Stage::Launched), protocol::Stage::WaitingForOutput),
        (Some(Stage::Waiting), protocol::Stage::WaitingForOutput),
        (Some(Stage::Content), protocol::Stage::PreparingContent),
        (Some(Stage::Preparing), protocol::Stage::Preparing),
        (Some(Stage::Prepared), protocol::Stage::Prepared),
        (Some(Stage::Submitted), protocol::Stage::Activating),
        (Some(Stage::RetiringOld), protocol::Stage::Activating),
        (Some(Stage::Confirming), protocol::Stage::Activating),
        (Some(Stage::AudioHandoff), protocol::Stage::Activating),
        (Some(Stage::Active), protocol::Stage::Active),
        (Some(Stage::Retiring), protocol::Stage::Retiring),
        (Some(Stage::Failed), protocol::Stage::Failed),
        (
            Some(Stage::CleanupUnconfirmed),
            protocol::Stage::RecoveryRequired,
        ),
    ] {
        assert_eq!(worker_stage(stage), expected, "{stage:?}");
    }
}

#[test]
fn assignment_round_trips_through_wire() {
    let value = json!({
        "output":"DP-1","project":"/w/aurora","dependencies":[["123","/w/base"]],
        "assets":"/opt/assets","fps_mode":"refresh-divisor","divisor":3,"presentation_mode":"fixed",
        "web":{"timezone":"UTC","renderer_policy":"software"},
        "pointer":false,"video_color":"cpu",
        "preset":"/w/presets/night",
        "properties":{
            "enabled":{"type":"bool","value":true},
            "speed":{"type":"number","value":2.5},
            "tint":{"type":"color","value":[0.25,0.5,0.75]},
            "label":{"type":"text","value":"night"},
            "quality":{"type":"combo","value":2.5},
            "palette":{"type":"combo","value":"blue"},
            "image":{"type":"file","value":"moon.png"},
            "folder":{"type":"directory","value":"images"},
            "texture":{"type":"scenetexture","value":"moon"}
        },
        "power":{"occluded":{"mode":"off"},"fullscreen":{"mode":"reduce","fps":5}},
        "position":[0.25,0.75],"playback_rate":1.5
    });
    let assignment = Assignment::parse(&value).unwrap();
    let wire = assignment.to_wire();
    assert_eq!(wire.output, "DP-1");
    assert_eq!(wire.fps, None);
    assert_eq!(wire.fps_mode, protocol::FpsMode::RefreshDivisor);
    assert_eq!(wire.divisor, Some(3));
    assert_eq!(wire.pointer, Some(false));
    assert_eq!(wire.video_color, protocol::VideoColor::Cpu);
    assert_eq!(wire.preset.as_deref(), Some(Path::new("/w/presets/night")));
    assert_eq!(
        wire.properties["speed"],
        protocol::PropertyValue::Number(2.5)
    );
    let power = wire
        .power
        .as_ref()
        .expect("non-default power reaches the wire");
    assert_eq!(power.occluded, Some(protocol::PowerPolicy::OFF));
    assert_eq!(power.fullscreen, Some(protocol::PowerPolicy::reduce(5)));
    assert_eq!(Assignment::from_wire(&wire).unwrap(), assignment);
    assert_eq!(assignment.value().unwrap(), value);
    assert_eq!(
        Assignment::parse(&assignment.value().unwrap()).unwrap(),
        assignment
    );

    let cap_value = json!({"output":"A","project":"/w","fps":72,"fit":"contain"});
    let cap = Assignment::parse(&cap_value).unwrap();
    let wire = cap.to_wire();
    assert_eq!(wire.fps_mode, protocol::FpsMode::Cap);
    assert_eq!((wire.fps, wire.divisor), (Some(72), None));
    assert_eq!(wire.fit, protocol::Fit::Contain);
    assert_eq!(Assignment::from_wire(&wire).unwrap(), cap);
    assert_eq!(cap.value().unwrap(), cap_value);
    assert_eq!(Assignment::parse(&cap.value().unwrap()).unwrap(), cap);
}

#[test]
fn set_assignment_refusal_names_output() {
    let mut assignment = protocol::Assignment::new("A", "/w");
    assignment.fps = Some(0);
    let error = validate(&Request::set_assignment(assignment).unwrap()).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    let message = error.message;
    assert!(
        message.contains("invalid assignment of output A"),
        "{message}"
    );
    assert!(message.contains("fps must be in 1..240"), "{message}");
}

#[test]
fn refusal_keeps_error_context_and_carries_its_code() {
    let marked =
        anyhow::Error::new(Refusal::new(ErrorCode::PendingTransaction, "pending")).context("outer");
    assert_eq!(format!("{marked:#}"), "outer: pending");
    assert_eq!(error_code(&marked, false), ErrorCode::PendingTransaction);
    let context = Err::<(), _>(anyhow::anyhow!("cause"))
        .context(Refusal::new(
            ErrorCode::PreflightFailed,
            "cannot open the selected project",
        ))
        .unwrap_err();
    assert_eq!(
        format!("{context:#}"),
        "cannot open the selected project: cause"
    );
    assert_eq!(error_code(&context, false), ErrorCode::PreflightFailed);
    let plain = anyhow::anyhow!("unclassified");
    assert_eq!(error_code(&plain, false), ErrorCode::Internal);
    assert_eq!(error_code(&plain, true), ErrorCode::DurabilityUncertain);
}

fn status(revision: u64) -> Status {
    Status {
        revision,
        durability_unknown: false,
        previous_owner_unconfirmed: false,
        last_error: None,
        desktop_policy: protocol::DesktopPolicyStatus {
            mode: protocol::DesktopMode::Off,
        },
        outputs: Vec::new(),
        wallpapers: Vec::new(),
        settings: protocol::ManagerSettings::default(),
        config: None,
        installation: wlr_control::protocol::InstallationStatus::default(),
        diagnostics: None,
    }
}

#[test]
fn hub_publishes_only_changes_and_marks_a_full_subscriber_lagged() {
    let hub = Arc::new(Hub::new(status(0)));
    assert!(
        !hub.publish(status(0)),
        "an equal snapshot is not republished"
    );
    let mut subscription = hub.subscribe(false).unwrap();
    assert_eq!(subscription.initial.seq, 1);
    assert!(hub.publish(status(1)));
    match subscription.next() {
        Next::Event(HubItem::Changed(seq, status)) => {
            assert_eq!(seq, 2);
            assert_eq!(status.revision, 1);
        }
        _ => panic!("expected status-changed"),
    }
    for revision in 2..(2 + SUBSCRIBER_BUFFER as u64 + 1) {
        hub.publish(status(revision));
    }
    assert!(matches!(subscription.next(), Next::Lagged));
    assert!(matches!(subscription.next(), Next::Idle));
    let others: Vec<_> = (1..MAX_SUBSCRIBERS)
        .map(|_| hub.subscribe(false).unwrap())
        .collect();
    assert!(matches!(hub.subscribe(false), Err(error) if error.code == ErrorCode::Busy));
    drop(others);
    assert!(
        hub.subscribe(false).is_ok(),
        "dropped subscriptions free their slots"
    );
    hub.publish(status(42));
    hub.close_all(Vec::new());
    assert!(matches!(hub.subscribe(false), Err(error) if error.code == ErrorCode::Terminating));
    assert!(matches!(
        subscription.next(),
        Next::Event(HubItem::Changed(_, status)) if status.revision == 42
    ));
    assert!(matches!(subscription.next(), Next::Closed));
}

#[test]
fn lagged_resync_skips_status_changes_covered_by_the_snapshot() {
    let hub = Arc::new(Hub::new(status(0)));
    let mut subscription = hub.subscribe(false).unwrap();
    let overflow_revision = SUBSCRIBER_BUFFER as u64 + 1;
    for revision in 1..=overflow_revision {
        assert!(hub.publish(status(revision)), "publish revision {revision}");
    }
    assert!(matches!(subscription.next(), Next::Lagged));

    let snapshot_revision = overflow_revision + 2;
    assert!(
        hub.publish(status(snapshot_revision - 1)),
        "publish before resync"
    );
    hub.emit(Event::OutputsChanged {
        outputs: Vec::new(),
    });
    assert!(
        hub.publish(status(snapshot_revision)),
        "publish the resync revision"
    );
    let Current {
        seq: snapshot_seq,
        status: snapshot,
        ..
    } = subscription.resync();
    assert_eq!(snapshot_seq, subscription.initial.seq + snapshot_revision);
    assert_eq!(snapshot.revision, snapshot_revision);

    let Next::Event(HubItem::Other(event)) = subscription.next() else {
        panic!("the outputs-changed event must survive an older queued status");
    };
    assert_eq!(
        *event,
        Event::OutputsChanged {
            outputs: Vec::new()
        }
    );
    assert!(
        matches!(subscription.next(), Next::Idle),
        "the queued status with the snapshot sequence must be skipped"
    );

    assert!(
        hub.publish(status(snapshot_revision + 1)),
        "publish a newer revision"
    );
    assert!(matches!(
        subscription.next(),
        Next::Event(HubItem::Changed(seq, _)) if seq == snapshot_seq + 1
    ));
}

#[test]
fn closing_hub_skips_status_changes_covered_by_lagged_resync() {
    let hub = Arc::new(Hub::new(status(0)));
    let mut subscription = hub.subscribe(false).unwrap();
    let overflow_revision = SUBSCRIBER_BUFFER as u64 + 1;
    for revision in 1..=overflow_revision {
        assert!(hub.publish(status(revision)));
    }
    assert!(matches!(subscription.next(), Next::Lagged));

    let revision = overflow_revision + 1;
    assert!(hub.publish(status(revision)));
    let terminal = Event::Transaction {
        output: "A".into(),
        phase: protocol::TransactionPhase::Failed,
        revision,
        message: None,
        code: Some(protocol::RejectedCode::Superseded),
        applied: None,
    };
    hub.close_all(vec![terminal.clone()]);
    let Current {
        seq: snapshot_seq,
        status: snapshot,
        ..
    } = subscription.resync();
    assert_eq!(snapshot_seq, subscription.initial.seq + revision);
    assert_eq!(snapshot.revision, revision);

    assert!(matches!(
        subscription.next(),
        Next::Event(HubItem::Other(event)) if *event == terminal
    ));
    assert!(matches!(subscription.next(), Next::Closed));
}

/// Pictures go only to subscribers that ask. A new one gets those in force
/// with its snapshot, a lagged one with the next; the same picture is not sent
/// twice, one taken anew after it had gone is.
#[test]
fn pictures_reach_those_who_ask_and_come_with_every_snapshot() {
    let shown = |path: &str| Event::WallpaperShown {
        output: "A".into(),
        project: "/w/a".into(),
        preset: None,
        picture: Some(path.into()),
        reason: None,
    };
    let of = |event: &Event| BTreeMap::from([("A".to_owned(), event.clone())]);
    let hub = Arc::new(Hub::new(status(0)));
    let mut plain = hub.subscribe(false).unwrap();
    assert_eq!(hub.pictures_asked(), None);
    let mut asking = hub.subscribe(true).unwrap();
    assert_eq!(hub.pictures_asked(), Some(1));
    assert_eq!(asking.initial.events().count(), 1, "nothing in force yet");

    let first = shown("/s/1.jpg");
    hub.show(of(&first));
    hub.show(of(&first));
    assert!(matches!(asking.next(), Next::Event(HubItem::Other(event)) if *event == first));
    assert!(matches!(asking.next(), Next::Idle));
    assert!(matches!(plain.next(), Next::Idle));
    let late = hub.subscribe(true).unwrap();
    assert_eq!(late.initial.events().nth(1), Some(first.clone()));
    assert_eq!(hub.pictures_asked(), Some(2), "another one asked");
    drop(late);

    hub.show(BTreeMap::new());
    hub.show(of(&first));
    assert!(matches!(asking.next(), Next::Event(HubItem::Other(event)) if *event == first));

    for revision in 1..=SUBSCRIBER_BUFFER as u64 + 1 {
        hub.publish(status(revision));
    }
    let second = shown("/s/2.jpg");
    hub.show(of(&second));
    assert!(matches!(asking.next(), Next::Lagged));
    assert_eq!(asking.resync().events().nth(1), Some(second));
    drop(asking);
    assert_eq!(hub.pictures_asked(), None);
}

#[test]
fn output_names_follow_the_protocol_alphabet() {
    assert!(wlr_control::protocol::valid_output_name("HDMI-A-1"));
    assert!(wlr_control::protocol::valid_output_name("eDP-1.2:x_y"));
    assert!(!wlr_control::protocol::valid_output_name(""));
    assert!(!wlr_control::protocol::valid_output_name("DP 1"));
    assert!(!wlr_control::protocol::valid_output_name(&"a".repeat(256)));
}

#[test]
fn power_is_reported_only_while_a_display_process_presents() {
    use super::super::desktop_policy::{Decision, Effect};
    let decision = Decision {
        effect: Effect::Run,
        reasons: Vec::new(),
    };
    for stage in [
        protocol::Stage::Prepared,
        protocol::Stage::Activating,
        protocol::Stage::Active,
    ] {
        let power = output_power(stage, &decision).expect("presenting stage reports power");
        assert_eq!(power.effect, protocol::PowerEffect::Run, "{stage:?}");
    }
    for stage in [
        protocol::Stage::Stopped,
        protocol::Stage::WaitingForOutput,
        protocol::Stage::PreparingContent,
        protocol::Stage::Preparing,
        protocol::Stage::Retiring,
        protocol::Stage::Failed,
        protocol::Stage::RecoveryRequired,
    ] {
        assert_eq!(output_power(stage, &decision), None, "{stage:?}");
    }
}

/// Each assignment command requires a divisor for `refresh-divisor` mode.
#[test]
fn refresh_divisor_without_divisor_is_refused_by_every_assignment_command() {
    let mut legacy = protocol::Assignment::new("DP-1", "/w/aurora");
    legacy.fps_mode = protocol::FpsMode::RefreshDivisor;
    legacy.fps = Some(60);
    let invalid = |request: Request| {
        let error = validate(&request).expect_err("refresh-divisor without a divisor is refused");
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
    };
    invalid(Request::Apply {
        config: protocol::DesiredConfig {
            assignments: vec![legacy.clone()],
            wallpapers: Default::default(),
            manager: None,
        },
        outputs: None,
    });
    invalid(Request::set_assignment(legacy.clone()).unwrap());
    assert!(
        Assignment::from_wire(&legacy).is_err(),
        "the typed validator refuses it too"
    );
    // With its divisor the same assignment passes every command.
    legacy.fps = None;
    legacy.divisor = Some(2);
    assert!(validate(&Request::set_assignment(legacy.clone()).unwrap()).is_ok());
    assert_eq!(
        Assignment::from_wire(&legacy).unwrap().fps_mode,
        wlr_platform::FpsMode::RefreshDivisor(
            wlr_platform::RefreshDivisor::new(2).expect("2 is a valid divisor")
        )
    );
}
