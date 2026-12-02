use super::*;
use crate::config::power::{Action, ManagerPower, OutputPower};
use wlr_host_env::clock::BootInstant;
use wlr_platform::desktop::Visibility;

fn visible(entries: &[(&str, Visibility)]) -> Option<BTreeMap<String, Visibility>> {
    Some(
        entries
            .iter()
            .map(|(name, visibility)| ((*name).to_owned(), *visibility))
            .collect(),
    )
}

fn effect(policy: &Policy, output: &str) -> Effect {
    policy.decide(output, &OutputPower::default()).effect
}

#[test]
fn other_audio_changes_mute_without_affecting_activity() {
    let mut policy = Policy::default();
    let power = OutputPower::default();
    let now = Instant::now();
    let report = |policy: &mut Policy, value| {
        policy
            .update(
                SignalUpdate::Global {
                    reason: Global::OtherAudio,
                    value,
                },
                now,
            )
            .unwrap();
    };
    policy.configure(Mode::Auto).unwrap();
    let running = policy.decide("A", &power);
    assert!(!policy.muted());
    report(&mut policy, Signal::Known(true));
    assert!(policy.muted());
    assert!(!policy.has_reasons());
    assert_eq!(policy.decide("A", &power), running);
    assert!(!policy.automatic_paused("A", &power));
    assert_eq!(policy.status()["global"]["other_audio"], "active");
    policy.configure(Mode::Off).unwrap();
    assert!(!policy.muted());
    policy.configure(Mode::Auto).unwrap();
    policy
        .set_manager(ManagerPower {
            automute: false,
            ..ManagerPower::default()
        })
        .unwrap();
    assert!(!policy.muted());
    policy.set_manager(ManagerPower::default()).unwrap();
    for value in [Signal::Known(false), Signal::Unknown, Signal::Unavailable] {
        report(&mut policy, Signal::Known(true));
        assert!(policy.muted());
        report(&mut policy, value);
        assert!(!policy.muted());
    }
}

#[test]
fn desktop_policy_requires_boolean_mute_and_delivers_it_across_surface_changes() {
    let (control, _events) = WorkerControl::for_test(Ticket {
        request: 9,
        connection: 0,
    });
    let policy = |revision, muted| {
        json!({"request":9,"sequence":0,"revision":revision,
        "paused":false,"cap":null,"members":null,"muted":muted})
    };
    let mut old = policy(1, json!(true));
    old.as_object_mut().unwrap().remove("muted");
    assert!(control.apply_desktop_policy(&old).is_err(), "six fields");
    old["extra"] = json!(true);
    assert!(control.apply_desktop_policy(&old).is_err(), "missing mute");
    assert!(
        control
            .apply_desktop_policy(&policy(1, json!("true")))
            .is_err()
    );
    assert!(!control.desktop_muted());
    control
        .apply_desktop_policy(&policy(1, json!(true)))
        .unwrap();
    assert!(control.desktop_muted());
    assert!(!control.desktop_paused());
    assert_ne!(control.geometry_changed(None).unwrap(), 0);
    // Configure can advance while the final unmute is on the worker socket.
    control
        .apply_desktop_policy(&policy(2, json!(false)))
        .unwrap();
    assert!(!control.desktop_muted());
    control
        .apply_desktop_policy(&policy(1, json!(true)))
        .unwrap();
    assert!(!control.desktop_muted());
}

#[test]
fn desktop_policy_reasons_are_output_local_and_unknown_removes_only_automatic() {
    let now = Instant::now();
    let later = now + HIDE_DELAY;
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    policy.manual(&["A".into()], true).unwrap();
    policy
        .source(1, 1, visible(&[("B", Visibility::Fullscreen)]), now)
        .unwrap();
    policy.advance(later).unwrap();
    assert!(policy.paused("A", &OutputPower::default()));
    assert!(policy.paused("B", &OutputPower::default()));
    assert!(!policy.paused("C", &OutputPower::default()));
    policy.source(1, 2, None, later).unwrap();
    assert!(policy.paused("A", &OutputPower::default()));
    assert_eq!(effect(&policy, "B"), Effect::Run);
    policy
        .source(1, 1, visible(&[("B", Visibility::Fullscreen)]), now)
        .unwrap();
    policy.advance(later).unwrap();
    assert_eq!(
        effect(&policy, "B"),
        Effect::Run,
        "stale source cannot reinstate a reason"
    );
    policy.source(2, 1, None, later).unwrap();
    policy
        .source(1, 99, visible(&[("B", Visibility::Fullscreen)]), now)
        .unwrap();
    policy.advance(later).unwrap();
    assert_eq!(effect(&policy, "B"), Effect::Run);
    // Unknown never sets a reason: open, full rate.
    policy
        .source(2, 2, visible(&[("B", Visibility::Unknown)]), now)
        .unwrap();
    policy.advance(later).unwrap();
    assert_eq!(effect(&policy, "B"), Effect::Run);
    policy.configure(Mode::Off).unwrap();
    assert!(policy.paused("A", &OutputPower::default()));
    policy.manual(&["A".into()], false).unwrap();
    assert!(!policy.paused("A", &OutputPower::default()));
}

#[test]
fn desktop_policy_hidden_reasons_wait_one_second_and_lift_at_once() {
    let now = Instant::now();
    let at = |millis| now + Duration::from_millis(millis);
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    policy
        .source(1, 1, visible(&[("A", Visibility::Occluded)]), now)
        .unwrap();
    policy.advance(at(999)).unwrap();
    assert_eq!(effect(&policy, "A"), Effect::Run, "Alt-Tab and animations");
    let status = policy.output_status("A", &OutputPower::default(), at(600));
    assert_eq!(
        status["pending"],
        json!({"visibility":"occluded","in_ms":400})
    );
    // A change between hidden kinds does not restart the delay.
    policy
        .source(1, 2, visible(&[("A", Visibility::Fullscreen)]), at(500))
        .unwrap();
    policy.advance(at(1000)).unwrap();
    assert_eq!(effect(&policy, "A"), Effect::Pause);
    // Fullscreen -> occluded while hidden: at once, only the effect changes.
    policy
        .source(1, 3, visible(&[("A", Visibility::Occluded)]), at(1100))
        .unwrap();
    assert_eq!(effect(&policy, "A"), Effect::Cap(15));
    let status = policy.output_status("A", &OutputPower::default(), at(1100));
    assert_eq!(status["summary"], "reduced: occluded");
    assert_eq!(status["cap"], 15);
    assert_eq!(status["reasons"], json!(["occluded"]));
    assert_eq!(status["pending"], Value::Null);
    // Becoming visible lifts the cap with no delay.
    policy
        .source(1, 4, visible(&[("A", Visibility::Open)]), at(1101))
        .unwrap();
    assert_eq!(effect(&policy, "A"), Effect::Run);
    // A short occlusion after that waits again.
    policy
        .source(1, 5, visible(&[("A", Visibility::Occluded)]), at(1200))
        .unwrap();
    policy.advance(at(2199)).unwrap();
    assert_eq!(effect(&policy, "A"), Effect::Run);
    policy.advance(at(2200)).unwrap();
    assert_eq!(effect(&policy, "A"), Effect::Cap(15));
}

#[test]
fn desktop_policy_strongest_effect_wins() {
    let now = Instant::now();
    let later = now + HIDE_DELAY;
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    policy
        .source(
            1,
            1,
            visible(&[("O", Visibility::Occluded), ("F", Visibility::Fullscreen)]),
            now,
        )
        .unwrap();
    policy.advance(later).unwrap();
    let power = |occluded, fullscreen| OutputPower {
        occluded,
        fullscreen,
    };
    for (output, power, expected, reasons) in [
        (
            "O",
            OutputPower::default(),
            Effect::Cap(15),
            vec![Reason::Occluded],
        ),
        ("O", power(Action::Off, Action::Pause), Effect::Run, vec![]),
        (
            "O",
            power(Action::Pause, Action::Off),
            Effect::Pause,
            vec![Reason::Occluded],
        ),
        (
            "F",
            OutputPower::default(),
            Effect::Pause,
            vec![Reason::Fullscreen],
        ),
        // Fullscreen also occludes: with fullscreen off, occluded still caps.
        (
            "F",
            power(Action::Reduce(15), Action::Off),
            Effect::Cap(15),
            vec![Reason::Occluded],
        ),
        (
            "F",
            power(Action::Reduce(20), Action::Reduce(10)),
            Effect::Cap(10),
            vec![Reason::Fullscreen, Reason::Occluded],
        ),
        ("X", OutputPower::default(), Effect::Run, vec![]),
    ] {
        let decision = policy.decide(output, &power);
        assert_eq!(decision.effect, expected, "{output} {power:?}");
        assert_eq!(decision.reasons, reasons, "{output} {power:?}");
    }
    // Machine-wide reasons apply to every output under manager.power.
    policy
        .set_manager(ManagerPower {
            battery: Action::Reduce(10),
            ..ManagerPower::default()
        })
        .unwrap();
    policy.global(Global::Battery, Some(true)).unwrap();
    assert_eq!(effect(&policy, "X"), Effect::Cap(10));
    assert_eq!(
        policy.decide("O", &OutputPower::default()).reasons,
        vec![Reason::Occluded, Reason::Battery]
    );
    policy.global(Global::Idle, Some(true)).unwrap();
    assert_eq!(
        effect(&policy, "X"),
        Effect::Pause,
        "idle pauses by default"
    );
    assert_eq!(
        policy.decide("X", &OutputPower::default()).summary(),
        "paused: idle"
    );
    policy.global(Global::Idle, None).unwrap();
    policy.global(Global::Locked, Some(true)).unwrap();
    assert_eq!(
        effect(&policy, "X"),
        Effect::Pause,
        "locked pauses by default"
    );
    assert_eq!(
        policy.decide("X", &OutputPower::default()).summary(),
        "paused: locked"
    );
    policy.global(Global::Locked, Some(false)).unwrap();
    assert_eq!(effect(&policy, "X"), Effect::Cap(10));
    policy.manual(&["X".into()], true).unwrap();
    assert_eq!(
        policy.decide("X", &OutputPower::default()).reasons,
        vec![Reason::Manual]
    );
    // The runtime switch removes every automatic reason, never the manual one.
    policy.configure(Mode::Off).unwrap();
    assert_eq!(effect(&policy, "X"), Effect::Pause);
    assert_eq!(effect(&policy, "O"), Effect::Run);
    assert_eq!(policy.status()["global"]["battery"], "active");
}

#[test]
fn desktop_policy_group_pauses_producer_only_when_every_live_member_pauses() {
    let run = Decision {
        effect: Effect::Run,
        reasons: vec![],
    };
    let cap = Decision {
        effect: Effect::Cap(15),
        reasons: vec![Reason::Occluded],
    };
    let pause = Decision {
        effect: Effect::Pause,
        reasons: vec![Reason::Fullscreen],
    };
    let (members, paused) = group_targets(
        [
            ("A", true, true, cap.clone()),
            ("B", true, true, run.clone()),
        ]
        .into_iter(),
    );
    assert!(!paused);
    assert_eq!(
        members,
        json!({"A":{"paused":false,"cap":15},"B":{"paused":false,"cap":null}})
    );
    let (_, paused) = group_targets(
        [
            ("A", true, true, cap.clone()),
            ("B", true, true, pause.clone()),
        ]
        .into_iter(),
    );
    assert!(!paused, "a capped member keeps the producer running");
    let (_, paused) = group_targets(
        [
            ("A", true, true, pause.clone()),
            ("B", false, true, run.clone()),
        ]
        .into_iter(),
    );
    assert!(paused, "absent members cannot keep the producer running");
    let (members, paused) =
        group_targets([("A", true, false, pause.clone()), ("B", true, true, pause)].into_iter());
    assert!(!paused, "a preparing member is never paused");
    assert_eq!(members["A"], json!({"paused":false,"cap":null}));
}

#[test]
fn desktop_policy_cap_reaches_the_worker_and_lifts_at_once() {
    use crate::manager_runtime::tests::Fixture;
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    fixture.install(vec![a]);
    let (a, mut peer) = fixture.cpu_worker("A");
    fixture.server.active.insert("A".into(), a);
    fixture.server.desktop.configure(Mode::Auto).unwrap();
    let source = crate::manager_runtime::desktop_signals::TestSource::default();
    source.publish(1, visible(&[("A", Visibility::Occluded)]));
    // Seen hidden long enough ago; the poll applies the delay against now.
    fixture
        .server
        .desktop
        .source(
            1,
            1,
            visible(&[("A", Visibility::Occluded)]),
            Instant::now() - HIDE_DELAY,
        )
        .unwrap();
    fixture
        .server
        .signals
        .set_layout(Some(Box::new(source.clone())));
    fixture.server.poll_desktop_policy().unwrap();
    let message = crate::manager_runtime::receive(&mut peer, 4096).unwrap();
    assert_eq!(message["policy"]["paused"], false);
    assert_eq!(message["policy"]["cap"], 15);
    let status = fixture.server.desktop.output_status(
        "A",
        &fixture.server.desired["A"].power,
        Instant::now(),
    );
    assert_eq!(status["summary"], "reduced: occluded");
    source.publish(1, visible(&[("A", Visibility::Open)]));
    fixture.server.poll_desktop_policy().unwrap();
    let message = crate::manager_runtime::receive(&mut peer, 4096).unwrap();
    assert_eq!(
        message["policy"]["cap"],
        Value::Null,
        "no hide delay on exit"
    );
    assert_eq!(message["policy"]["paused"], false);
    // A cap never touches controller audio or the pause path.
    assert!(!fixture.server.desktop.paused("A", &OutputPower::default()));
}

#[test]
fn desktop_policy_cumulative_names_and_replacement_remain_bounded() {
    let mut policy = Policy::default();
    let names: Vec<_> = (0..32).map(|index| format!("output-{index}")).collect();
    policy.manual(&names, true).unwrap();
    let before = policy.status();
    assert!(policy.manual(&["overflow".into()], true).is_err());
    assert_eq!(policy.status(), before);
    policy.retain(&BTreeSet::from([names[0].clone()])).unwrap();
    assert!(policy.paused(&names[0], &OutputPower::default()));
    assert!(!policy.paused(&names[1], &OutputPower::default()));
    policy.manual(&["replacement".into()], true).unwrap();
    let before = policy.status();
    assert!(
        policy
            .source(
                1,
                1,
                Some(
                    (0..33)
                        .map(|index| (format!("x{index}"), Visibility::Occluded))
                        .collect()
                ),
                Instant::now(),
            )
            .is_err()
    );
    assert_eq!(policy.status(), before);
}

#[test]
fn desktop_policy_worker_surface_epoch_and_revision_cannot_replay_pause() {
    let (wire, peer) = UnixStream::pair().unwrap();
    let stop = wlr_platform::StopToken::default();
    let (control, join) = WorkerControl::connect(
        wire,
        Ticket {
            request: 9,
            connection: 0,
        },
        stop.clone(),
    )
    .unwrap();
    let policy = |sequence, revision, paused| json!({"request":9,"sequence":sequence,"revision":revision,"paused":paused,"cap":null,"members":null,"muted":false});
    control.apply_desktop_policy(&policy(0, 1, true)).unwrap();
    assert!(control.desktop_paused());
    assert!(
        !control.presentation_allowed(),
        "pause cannot invent activation"
    );
    let sequence = control.geometry_changed(None).unwrap();
    control.apply_desktop_policy(&policy(0, 2, false)).unwrap();
    assert!(
        control.desktop_paused(),
        "old-surface delivery cannot resume current consumer"
    );
    control
        .apply_desktop_policy(&policy(sequence, 3, false))
        .unwrap();
    assert!(!control.desktop_paused());
    control
        .apply_desktop_policy(&policy(sequence, 2, true))
        .unwrap();
    assert!(!control.desktop_paused());
    assert!(
        control
            .apply_desktop_policy(&policy(sequence, 3, true))
            .is_err()
    );
    let mut wrong = policy(sequence, 4, true);
    wrong["request"] = json!(8);
    assert!(control.apply_desktop_policy(&wrong).is_err());
    assert!(!control.desktop_paused() && !stop.is_stopped());
    // A cap is not a pause: presentation is limited, nothing stops.
    let mut capped = policy(sequence, 4, false);
    capped["cap"] = json!(15);
    control.apply_desktop_policy(&capped).unwrap();
    assert!(!control.desktop_paused());
    assert_eq!(control.desktop_cap(), Some(15));
    let mut lifted = policy(sequence, 5, false);
    lifted["cap"] = Value::Null;
    control.apply_desktop_policy(&lifted).unwrap();
    assert_eq!(control.desktop_cap(), None);
    for cap in [json!(0), json!(241), json!("15")] {
        let mut wrong = policy(sequence, 6, false);
        wrong["cap"] = cap;
        assert!(control.apply_desktop_policy(&wrong).is_err());
    }
    stop.stop();
    drop(peer);
    let _ = join.join().unwrap();
}

#[test]
fn desktop_policy_manager_commands_preserve_intent_and_prune_replaced_domain() {
    use crate::manager_runtime::tests::Fixture;
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    let b = fixture.assignment("B");
    fixture.install(vec![a, b]);
    fixture.server.enabled.extend(["A".into(), "B".into()]);
    fixture.server.persist(None, false).unwrap();
    let before = fixture.server.store.read().unwrap();
    use crate::manager_runtime::tests::{outputs, run_accepted};
    use wlr_control::protocol::{Request, ServerFrame};
    let a = outputs(Some("A"));
    let b = outputs(Some("B"));
    for request in [
        Request::Pause { outputs: a.clone() },
        Request::Pause { outputs: b },
        Request::Resume { outputs: a },
    ] {
        let reply = run_accepted(&mut fixture.server, request).unwrap();
        assert!(matches!(reply, ServerFrame::Result { .. }), "{reply:?}");
    }
    let power = OutputPower::default();
    assert!(
        !fixture.server.desktop.paused("A", &power) && fixture.server.desktop.paused("B", &power)
    );
    assert_eq!(
        fixture.server.store.read().unwrap(),
        before,
        "pause never changes enabled, desired, confirmed or history"
    );
    fixture.server.desired.remove("B");
    fixture.server.poll_desktop_policy().unwrap();
    assert!(!fixture.server.desktop.paused("B", &power));
    let error = Policy::parse_mode(&json!({"version":1,"mode":"off"}))
        .unwrap_err()
        .to_string();
    assert!(error.contains("version 2"), "{error}");
    assert!(
        Policy::parse_mode(&json!({"version":2,"mode":"auto","geometry_heuristic":true})).is_err()
    );
    assert_eq!(
        Policy::parse_mode(&json!({"version":2,"mode":"auto"})).unwrap(),
        Mode::Auto
    );
    let error = Policy::parse_mode(&json!({"version":2,"mode":"niri"}))
        .unwrap_err()
        .to_string();
    assert_eq!(error, "unsupported desktop policy mode");
    assert!(Policy::parse_mode(&json!({"version":3,"mode":"auto"})).is_err());
    assert_eq!(Mode::Auto.name(), "auto");
    fixture.server.desktop.mode = Mode::Auto;
    assert_eq!(fixture.server.desktop.status()["mode"], "auto");
    let bytes = br#"{"version":2,"mode":"off"}"#;
    assert!(matches!(
        fixture.server.store.replace_desktop_policy(bytes).unwrap(),
        Durability::Durable
    ));
    assert_eq!(
        fixture.server.store.read_desktop_policy().unwrap().unwrap(),
        bytes
    );
    assert_eq!(fixture.server.store.read().unwrap(), before);
}

#[test]
fn desktop_policy_delivery_failure_does_not_starve_independent_recipient() {
    use crate::manager_runtime::tests::Fixture;
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    let b = fixture.assignment("B");
    fixture.install(vec![a, b]);
    let (a, peer_a) = fixture.cpu_worker("A");
    drop(peer_a);
    let (mut b, mut peer_b) = fixture.cpu_worker("B");
    b.ticket.request = 2;
    fixture.server.active.insert("A".into(), a);
    fixture.server.active.insert("B".into(), b);
    fixture
        .server
        .desktop
        .manual(&["A".into(), "B".into()], true)
        .unwrap();
    assert!(fixture.server.poll_desktop_policy().is_err());
    let message = crate::manager_runtime::receive(&mut peer_b, 4096).unwrap();
    assert_eq!(message["policy"]["paused"], true);
    assert!(
        !fixture.server.desktop_delivery.contains_key(&(1, 1)),
        "failed delivery is never cached as success"
    );
    fixture.server.desktop.manual(&["B".into()], false).unwrap();
    assert!(fixture.server.poll_desktop_policy().is_err());
    let message = crate::manager_runtime::receive(&mut peer_b, 4096).unwrap();
    assert_eq!(
        message["policy"]["paused"], false,
        "B resumes despite A's persistent transport failure"
    );
    assert_eq!(fixture.server.active["B"].stage, Stage::Active);
    assert_eq!(fixture.server.active["B"].clean, None);
}

#[test]
fn desktop_policy_battery_reason_follows_power_transitions() {
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    policy
        .set_manager(ManagerPower {
            battery: Action::Reduce(15),
            ..ManagerPower::default()
        })
        .unwrap();
    for (on_battery, expected) in [
        (Some(false), Effect::Run),
        (Some(true), Effect::Cap(15)),
        (Some(false), Effect::Run),
        // A lost source sets no reason.
        (None, Effect::Run),
    ] {
        policy.global(Global::Battery, on_battery).unwrap();
        assert_eq!(effect(&policy, "A"), expected, "{on_battery:?}");
    }
}

#[test]
fn desktop_policy_locked_pauses_by_default_and_unlock_resumes_at_once() {
    assert_eq!(ManagerPower::default().locked, Action::Pause);
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    let start = Instant::now();
    // Locked takes effect without any delay, and unlocking resumes in the
    // same pass: no hide delay, no waiting for the next tick.
    for (locked, expected) in [
        (Some(false), Effect::Run),
        (Some(true), Effect::Pause),
        (Some(false), Effect::Run),
        (Some(true), Effect::Pause),
        // A lost or missing source (no bus, no logind) sets no reason.
        (None, Effect::Run),
    ] {
        policy.global(Global::Locked, locked).unwrap();
        policy.advance(start).unwrap();
        assert_eq!(effect(&policy, "A"), expected, "{locked:?}");
        assert_eq!(
            policy.decide("A", &OutputPower::default()).reasons,
            if expected == Effect::Pause {
                vec![Reason::Locked]
            } else {
                vec![]
            },
        );
    }
    assert_eq!(policy.status()["global"]["locked"], "unknown");
    // `off` keeps the wallpaper running under the lock screen.
    policy
        .set_manager(ManagerPower {
            locked: Action::Off,
            ..ManagerPower::default()
        })
        .unwrap();
    policy.global(Global::Locked, Some(true)).unwrap();
    assert_eq!(effect(&policy, "A"), Effect::Run);
}

/// A version-1 policy is set aside and service startup uses the default (не запускался)
#[test]
fn saved_desktop_policy_sets_aside_v1_and_uses_the_service_default() {
    use crate::manager_runtime::tests::Fixture;
    let fixture = Fixture::new();
    let store = &fixture.server.store;
    let bytes = br#"{"version":1,"mode":"off"}"#;
    store.replace_desktop_policy(bytes).unwrap();

    let saved = Policy::load_saved(store).unwrap();
    assert_eq!(saved, None);
    assert_eq!(saved.unwrap_or(Mode::SERVICE_DEFAULT), Mode::Auto);
    assert!(store.read_desktop_policy().unwrap().is_none());
    assert_eq!(
        std::fs::read(fixture.root.join("state/desktop-policy.json.old-v1")).unwrap(),
        bytes
    );
}

#[test]
fn oversized_foreign_desktop_policy_is_set_aside_and_uses_the_service_default() {
    use crate::manager_runtime::tests::Fixture;
    use std::fs::{self, OpenOptions};
    use std::io::Write as _;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let fixture = Fixture::new();
    let directory = fixture.root.join("state");
    let path = directory.join("desktop-policy.json");
    let mut bytes = br#"{"version":3,"mode":"off"}"#.to_vec();
    bytes.resize(4096 + 1, b' ');
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    file.write_all(&bytes).unwrap();
    let original = file.metadata().unwrap();
    drop(file);

    let saved = Policy::load_saved(&fixture.server.store).unwrap();
    assert_eq!(saved, None);
    assert_eq!(saved.unwrap_or(Mode::SERVICE_DEFAULT), Mode::Auto);
    assert!(!path.exists());
    let backup_path = directory.join("desktop-policy.json.old-vunknown");
    let backup = fs::metadata(&backup_path).unwrap();
    assert_eq!(backup.ino(), original.ino());
    assert_eq!(backup.len(), original.len());
    assert_eq!(fs::read(backup_path).unwrap(), bytes);
}

fn machine(reason: Global, value: bool) -> SignalUpdate {
    SignalUpdate::Global {
        reason,
        value: Signal::Known(value),
    }
}

/// One journal line per machine-wide pause edge (idle, lock): the start, and
/// the end with the pause duration; a repeated value logs nothing.
#[test]
fn desktop_policy_machine_pause_edges_log_one_line_each_with_duration() {
    let start = Instant::now();
    let boot = BootInstant::from_offset(Duration::from_secs(7));
    // Both clocks move together: no suspend in between.
    let now = Now {
        monotonic: start,
        boot,
    };
    let after = |elapsed: Duration| Now {
        monotonic: start + elapsed,
        boot: boot.checked_add(elapsed).unwrap(),
    };
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    policy.update_at(machine(Global::Idle, true), now).unwrap();
    policy.update_at(machine(Global::Idle, true), now).unwrap();
    assert_eq!(policy.take_journal(), ["manager: idle pause started"]);
    let later = after(Duration::from_secs(90));
    policy
        .update_at(machine(Global::Locked, true), later)
        .unwrap();
    policy
        .update_at(machine(Global::Idle, false), later)
        .unwrap();
    assert_eq!(
        policy.take_journal(),
        [
            "manager: locked pause started",
            "manager: idle pause ended after 90.0 s"
        ]
    );
    policy
        .update_at(
            SignalUpdate::Global {
                reason: Global::Locked,
                value: Signal::Unknown,
            },
            after(Duration::from_millis(91_500)),
        )
        .unwrap();
    assert_eq!(
        policy.take_journal(),
        ["manager: locked pause ended after 1.5 s"]
    );
    assert!(policy.take_journal().is_empty(), "drained");
    // A reason whose policy is not `pause` and the battery reason log nothing.
    policy
        .set_manager(ManagerPower {
            idle: Action::Off,
            ..ManagerPower::default()
        })
        .unwrap();
    policy
        .update_at(machine(Global::Idle, true), later)
        .unwrap();
    policy
        .update_at(machine(Global::Battery, true), later)
        .unwrap();
    assert!(policy.take_journal().is_empty());
}

/// A pause with a suspend inside lasts the wall time a person lived through:
/// the boot clock counts the sleep, the monotonic clock does not (backlog 47).
#[test]
fn desktop_policy_machine_pause_duration_counts_suspended_time() {
    let start = Instant::now();
    let boot = BootInstant::from_offset(Duration::from_secs(100));
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    let asleep = Now {
        monotonic: start,
        boot,
    };
    policy
        .update_at(machine(Global::Locked, true), asleep)
        .unwrap();
    // Two seconds awake, one hour suspended.
    let woken = Now {
        monotonic: start + Duration::from_secs(2),
        boot: boot.checked_add(Duration::from_secs(3602)).unwrap(),
    };
    policy
        .update_at(machine(Global::Locked, false), woken)
        .unwrap();
    assert_eq!(
        policy.take_journal(),
        [
            "manager: locked pause started",
            "manager: locked pause ended after 3602.0 s"
        ]
    );
}
