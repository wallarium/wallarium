//! Desktop signal sources: each starts only when the configuration wants it
//! and the desktop provides it, independently of the others, and only
//! changes reach the policy.
use super::environment::{layout_from_vars, plasma, select_idle, select_layout, x11_session};
use super::*;
#[cfg(target_os = "linux")]
use crate::manager_runtime::desktop_policy::Reason;
use crate::manager_runtime::desktop_policy::{self, Effect, Policy};
#[cfg(target_os = "linux")]
use crate::manager_runtime::session_lock::tests::FakeBus;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU64, Ordering};
use wlr_platform::desktop::{Adapter, IdleSource, LayoutEndpoint, Visibility};

#[cfg(target_os = "linux")]
static NEXT: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "linux")]
fn temp(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "wlr-desktop-signals-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&path).unwrap();
    path
}

/// A fake `/sys/class/power_supply` with one system battery and mains
/// `online`.
#[cfg(target_os = "linux")]
fn sysfs(online: bool) -> PathBuf {
    let root = temp("sysfs");
    for (name, attributes) in [
        (
            "AC0",
            vec![
                ("type", "Mains"),
                ("online", if online { "1" } else { "0" }),
            ],
        ),
        (
            "BAT0",
            vec![
                ("type", "Battery"),
                ("present", "1"),
                ("status", "Discharging"),
            ],
        ),
    ] {
        let supply = root.join(name);
        fs::create_dir(&supply).unwrap();
        for (attribute, value) in attributes {
            fs::write(supply.join(attribute), format!("{value}\n")).unwrap();
        }
    }
    root
}

fn all_wanted() -> Wants {
    Wants::of(
        Mode::Auto,
        ManagerPower {
            battery: Action::Reduce(20),
            ..ManagerPower::default()
        },
        [&OutputPower::default()],
        false,
    )
}

/// Polls `signals` into `policy` until `done` holds for the forwarded
/// updates, collecting them.
#[cfg(target_os = "linux")]
fn poll_until(
    signals: &mut Signals,
    policy: &mut Policy,
    mut done: impl FnMut(&[SignalUpdate]) -> bool,
) -> Vec<SignalUpdate> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    loop {
        signals
            .poll(BTreeMap::new, |update| {
                seen.push(update.clone());
                policy.update(update, Instant::now())
            })
            .unwrap();
        if done(&seen) {
            return seen;
        }
        assert!(Instant::now() < deadline, "{seen:?}");
        thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(target_os = "linux")]
fn global(seen: &[SignalUpdate], reason: Global) -> Option<&Signal<bool>> {
    seen.iter().rev().find_map(|update| match update {
        SignalUpdate::Global { reason: r, value } if *r == reason => Some(value),
        _ => None,
    })
}

#[test]
fn desktop_signals_wants_follow_the_switch_the_policies_and_the_assignments() {
    let manager = ManagerPower::default();
    let open = OutputPower::default();
    assert_eq!(
        Wants::of(Mode::Off, manager, [&open], false),
        Wants {
            stacking: true,
            ..Wants::default()
        },
        "desktop-policy off: only the wallpaper's place is held"
    );
    let wants = Wants::of(Mode::Auto, manager, [], false);
    assert_eq!(
        wants,
        Wants {
            layout: false,
            idle: Some(Duration::from_secs(600)),
            locked: true,
            battery: false,
            other_audio: false,
            stacking: false,
        },
        "no assignment needs the layout; battery is off by default"
    );
    assert!(Wants::of(Mode::Auto, manager, [&open], false).layout);
    let neither = OutputPower {
        occluded: Action::Off,
        fullscreen: Action::Off,
    };
    assert!(!Wants::of(Mode::Auto, manager, [&neither], false).layout);
    let fullscreen_only = OutputPower {
        occluded: Action::Off,
        ..OutputPower::default()
    };
    assert!(Wants::of(Mode::Auto, manager, [&neither, &fullscreen_only], false).layout);
    let quiet = ManagerPower {
        idle: Action::Off,
        locked: Action::Off,
        ..manager
    };
    let wants = Wants::of(Mode::Auto, quiet, [&open], false);
    assert_eq!(
        (wants.idle, wants.locked, wants.battery),
        (None, false, false)
    );
}

#[test]
fn other_audio_requires_auto_automute_and_an_audible_owner() {
    let manager = ManagerPower::default();
    let wants = |mode, manager, audible| Wants::of(mode, manager, [], audible).other_audio;
    assert!(wants(Mode::Auto, manager, true));
    assert!(!wants(Mode::Auto, manager, false));
    assert!(!wants(Mode::Off, manager, true));
    assert!(!wants(
        Mode::Auto,
        ManagerPower {
            automute: false,
            ..manager
        },
        true
    ));
}

#[test]
fn other_audio_resends_and_reports_when_observation_ends() {
    let mut signals = Signals::new(Environment::unsupported());
    let waker = crate::wake::Waker::new().unwrap();
    signals
        .sync(
            Wants {
                other_audio: true,
                ..Wants::default()
            },
            &waker,
        )
        .unwrap();
    assert!(!signals.running().4);
    assert_eq!(signals.other_audio_status(), Value::Null);

    let poll = |signals: &mut Signals| {
        let mut updates = Vec::new();
        signals
            .poll(BTreeMap::new, |update| {
                updates.push(update);
                Ok(())
            })
            .unwrap();
        updates
    };
    let update = |value| SignalUpdate::Global {
        reason: Global::OtherAudio,
        value,
    };
    signals.publish_other_audio(OtherAudioSnapshot {
        revision: 1,
        playing: None,
        watch: "starting",
        streams: Vec::new(),
    });
    assert!(signals.running().4);
    assert_eq!(poll(&mut signals), [update(Signal::Unknown)]);
    assert!(poll(&mut signals).is_empty());
    signals.resend();
    assert_eq!(poll(&mut signals), [update(Signal::Unknown)]);
    signals.sync(Wants::default(), &waker).unwrap();
    assert_eq!(poll(&mut signals), [update(Signal::Unavailable)]);
    assert!(!signals.running().4);
    assert!(poll(&mut signals).is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_signals_lock_and_battery_work_without_niri_or_wayland() {
    let bus = FakeBus::start(true);
    let root = sysfs(false);
    let mut environment = Environment::none();
    environment.system_bus = Some((bus.path.clone(), "37".into()));
    environment.power_supply = Some(root.clone());
    let mut signals = Signals::new(environment);
    let waker = crate::wake::Waker::new().unwrap();
    signals.sync(all_wanted(), &waker).unwrap();
    assert_eq!(
        signals.running(),
        (false, false, true, true, false),
        "no niri socket and no display: layout and idle are unavailable, the rest runs"
    );
    assert_eq!(signals.layout_status()["stream"], "unavailable");
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    policy
        .set_manager(ManagerPower {
            battery: Action::Reduce(20),
            ..ManagerPower::default()
        })
        .unwrap();
    poll_until(&mut signals, &mut policy, |seen| {
        global(seen, Global::Battery) == Some(&Signal::Known(true))
            && global(seen, Global::Locked) == Some(&Signal::Known(false))
    });
    let decision = policy.decide("A", &OutputPower::default());
    assert_eq!(decision.reasons, vec![Reason::Battery]);
    assert_eq!(decision.cap(), Some(20));
    bus.set_locked(true);
    poll_until(&mut signals, &mut policy, |seen| {
        global(seen, Global::Locked) == Some(&Signal::Known(true))
    });
    assert!(policy.decide("A", &OutputPower::default()).paused());
    assert_eq!(policy.status()["global"]["locked"], "active");
    // Not wanted any more: both stop, and their end clears the reasons.
    signals.sync(Wants::default(), &waker).unwrap();
    assert_eq!(signals.running(), (false, false, false, false, false));
    let seen = poll_until(&mut signals, &mut policy, |seen| seen.len() >= 2);
    assert_eq!(global(&seen, Global::Locked), Some(&Signal::Unavailable));
    assert_eq!(global(&seen, Global::Battery), Some(&Signal::Unavailable));
    assert_eq!(
        policy.decide("A", &OutputPower::default()).effect,
        Effect::Run
    );
    assert_eq!(policy.status()["global"]["battery"], "unknown");
    assert_eq!(signals.lock_status(), Value::Null);
    // Without the watcher status names no power source.
    assert_eq!(
        signals.power_supply_status(),
        json!({"power":null,"watch":"off"})
    );
    drop(signals);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_signals_unreachable_sources_are_unavailable_and_set_no_reason() {
    // A file at the sysfs path makes the read fail. A missing directory
    // would describe a machine with no battery.
    let root = temp("unreadable-sysfs");
    let unreadable = root.join("power_supply");
    fs::write(&unreadable, "").unwrap();
    let mut environment = Environment::none();
    environment.power_supply = Some(unreadable);
    let mut signals = Signals::new(environment);
    let waker = crate::wake::Waker::new().unwrap();
    signals.sync(all_wanted(), &waker).unwrap();
    assert_eq!(signals.running(), (false, false, false, true, false));
    let deadline = Instant::now() + Duration::from_secs(10);
    while signals.power_supply_status()["watch"] == "starting" {
        assert!(
            Instant::now() < deadline,
            "battery watcher never read sysfs"
        );
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        signals.power_supply_status(),
        json!({"power":null,"watch":"polling"})
    );
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    policy
        .set_manager(ManagerPower {
            battery: Action::Reduce(20),
            ..ManagerPower::default()
        })
        .unwrap();
    let mut seen = Vec::new();
    signals
        .poll(BTreeMap::new, |update| {
            seen.push(update.clone());
            policy.update(update, Instant::now())
        })
        .unwrap();
    assert_eq!(
        seen,
        [SignalUpdate::Global {
            reason: Global::Battery,
            value: Signal::Unknown,
        }]
    );
    let decision = policy.decide("A", &OutputPower::default());
    assert_eq!(decision.effect, Effect::Run);
    assert!(decision.reasons.is_empty(), "{decision:?}");
    for reason in ["idle", "locked", "battery"] {
        assert_eq!(policy.status()["global"][reason], "unknown", "{reason}");
    }
    assert_eq!(signals.lock_status(), Value::Null);
    drop(signals);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn desktop_signals_forward_only_changes() {
    let source = TestSource::default();
    let mut signals = Signals::new(Environment::none());
    signals.set_layout(Some(Box::new(source.clone())));
    let mut forwarded = Vec::new();
    let poll = |signals: &mut Signals, built: &mut u32| {
        let mut updates = Vec::new();
        signals
            .poll(
                || {
                    *built += 1;
                    BTreeMap::new()
                },
                |update| {
                    updates.push(update);
                    Ok(())
                },
            )
            .unwrap();
        updates
    };
    let mut built = 0;
    let visible = |visibility| Some(BTreeMap::from([("A".to_owned(), visibility)]));
    source.publish(1, visible(Visibility::Occluded));
    forwarded.extend(poll(&mut signals, &mut built));
    assert_eq!(
        forwarded,
        vec![SignalUpdate::Visibility {
            epoch: 1,
            revision: 1,
            value: Signal::Known(BTreeMap::from([("A".to_owned(), Visibility::Occluded)])),
        }]
    );
    // Nothing changed: nothing forwarded, however often the manager polls.
    for _ in 0..100 {
        assert!(poll(&mut signals, &mut built).is_empty());
    }
    // A reset policy (`desktop-policy` reconfigured) gets the current value
    // again, once.
    signals.resend();
    assert_eq!(poll(&mut signals, &mut built).len(), 1);
    assert!(poll(&mut signals, &mut built).is_empty());
    source.publish(1, None);
    assert_eq!(
        poll(&mut signals, &mut built),
        vec![SignalUpdate::Visibility {
            epoch: 1,
            revision: 2,
            value: Signal::Unknown,
        }]
    );
    // The policy itself ignores a repeated value: no new policy revision.
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    let update = SignalUpdate::Global {
        reason: Global::Idle,
        value: Signal::Known(true),
    };
    policy.update(update.clone(), Instant::now()).unwrap();
    let revision = policy.status()["revision"].clone();
    policy.update(update, Instant::now()).unwrap();
    assert_eq!(policy.status()["revision"], revision);
    // Dropping the layout forwards its end once; without a layout source the
    // output sizes are never built.
    signals.set_layout(None);
    let built_before = built;
    assert_eq!(
        poll(&mut signals, &mut built),
        vec![SignalUpdate::Visibility {
            epoch: 0,
            revision: 0,
            value: Signal::Unavailable,
        }]
    );
    assert!(poll(&mut signals, &mut built).is_empty());
    assert_eq!(built, built_before);
}

#[test]
fn desktop_signals_layout_end_lets_a_new_source_start_over() {
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    let start = Instant::now();
    let occluded = |epoch, revision| SignalUpdate::Visibility {
        epoch,
        revision,
        value: Signal::Known(BTreeMap::from([("A".to_owned(), Visibility::Occluded)])),
    };
    policy.update(occluded(5, 9), start).unwrap();
    policy
        .update(occluded(5, 9), start + desktop_policy::HIDE_DELAY)
        .unwrap();
    assert_eq!(
        policy.decide("A", &OutputPower::default()).effect,
        Effect::Cap(15)
    );
    policy
        .update(
            SignalUpdate::Visibility {
                epoch: 0,
                revision: 0,
                value: Signal::Unavailable,
            },
            start + desktop_policy::HIDE_DELAY,
        )
        .unwrap();
    assert_eq!(
        policy.decide("A", &OutputPower::default()).effect,
        Effect::Run
    );
    // A restarted source counts from epoch 1 again and is not stale.
    let later = start + desktop_policy::HIDE_DELAY * 2;
    policy.update(occluded(1, 1), later).unwrap();
    policy
        .update(occluded(1, 1), later + desktop_policy::HIDE_DELAY)
        .unwrap();
    assert_eq!(
        policy.decide("A", &OutputPower::default()).effect,
        Effect::Cap(15)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_signals_server_starts_only_what_the_configuration_needs() {
    use crate::manager_runtime::tests::Fixture;
    let mut fixture = Fixture::new();
    let root = sysfs(true);
    fixture.server.signals.environment_mut().power_supply = Some(root.clone());
    // Automatic reasons off (unconfigured policy): nothing runs.
    fixture.server.poll_desktop_policy().unwrap();
    assert_eq!(
        fixture.server.signals.running(),
        (false, false, false, false, false)
    );
    // Auto with the default battery policy (off): no power-supply watcher, and
    // status does not read sysfs itself: it is built before every launch.
    fixture.server.configure_desktop(Mode::Auto).unwrap();
    assert!(!fixture.server.signals.running().3);
    assert_eq!(
        fixture.server.status().unwrap()["power_supply"],
        json!({"power":null,"watch":"off"})
    );
    // A battery policy starts it; dropping the policy stops it and clears
    // the reason.
    fixture
        .server
        .desktop
        .set_manager(ManagerPower {
            battery: Action::Reduce(15),
            ..ManagerPower::default()
        })
        .unwrap();
    fixture.server.poll_desktop_policy().unwrap();
    assert!(fixture.server.signals.running().3);
    fixture
        .server
        .desktop
        .set_manager(ManagerPower::default())
        .unwrap();
    fixture.server.poll_desktop_policy().unwrap();
    assert!(!fixture.server.signals.running().3);
    assert_eq!(
        fixture.server.desktop.status()["global"]["battery"],
        "unknown"
    );
    // The layout is wanted while an assignment can act on it; this
    // environment has no compositor adapter, which status shows.
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.poll_desktop_policy().unwrap();
    assert!(!fixture.server.signals.running().0);
    assert_eq!(
        fixture.server.status().unwrap()["desktop_source"]["stream"],
        "unavailable",
        "wanted, but no compositor adapter in this environment"
    );
    // A running layout source stops once no assignment reacts to it.
    fixture
        .server
        .signals
        .set_layout(Some(Box::new(TestSource::default())));
    let mut assignment = fixture.assignment("B");
    assignment.power = OutputPower {
        occluded: Action::Off,
        fullscreen: Action::Off,
    };
    fixture.install(vec![assignment]);
    fixture.server.poll_desktop_policy().unwrap();
    assert!(
        !fixture.server.signals.running().0,
        "no assignment reacts to the layout: the source stops"
    );
    assert_eq!(
        fixture.server.status().unwrap()["desktop_source"],
        Value::Null
    );
    fixture.server.configure_desktop(Mode::Off).unwrap();
    assert_eq!(
        fixture.server.signals.running(),
        (false, false, false, false, false)
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_signals_detect_reads_the_process_environment() {
    // The startup registry probe can supply a layout without a named adapter.
    let environment = Environment::detect();
    let named = layout_from_vars(|name| std::env::var_os(name));
    // Without a compositor named by the variables, a Wayland compositor with
    // the foreign-toplevel global may still provide the layout.
    if !(named.is_none()
        && environment.layout == Some(LayoutEndpoint::Snapshot(Adapter::ForeignToplevel)))
    {
        assert_eq!(environment.layout, named);
    }
    assert_eq!(
        environment.power_supply.as_deref(),
        Some(Path::new(power_supply::SYSFS)),
        "the standard sysfs class"
    );
    assert!(environment.uevents);
    let (bus, session) = environment.system_bus.unwrap();
    assert!(bus.is_absolute(), "{bus:?}");
    assert!(!session.is_empty());
}

#[test]
fn desktop_signals_compositor_profile_is_visible_in_status() {
    // No display: nothing to report (unit tests never reach the compositor).
    assert_eq!(
        Signals::new(Environment::none()).compositor_status(),
        Value::Null
    );
    let mut environment = Environment::none();
    environment.compositor = Some(Compositor::from(wlr_platform::CompositorDetection {
        profile: wlr_platform::CompositorProfile::KWin,
        source: wlr_platform::ProfileSource::Registry,
        probe_error: None,
        foreign_toplevel: false,
        window_tags: None,
        lock_notify: false,
    }));
    assert_eq!(
        Signals::new(environment.clone()).compositor_status(),
        json!({"profile":"kwin","layer_namespace":"desktop","source":"registry","probe_error":null})
    );
    // Without a registry the fallback is named, with the reason.
    environment.compositor = Some(Compositor::from(wlr_platform::CompositorDetection {
        profile: wlr_platform::CompositorProfile::Generic,
        source: wlr_platform::ProfileSource::CurrentDesktop,
        probe_error: Some(wlr_platform::ProbeError::Timeout(Duration::from_secs(1))),
        foreign_toplevel: false,
        window_tags: None,
        lock_notify: false,
    }));
    assert_eq!(
        Signals::new(environment).compositor_status(),
        json!({"profile":"generic","layer_namespace":"wallarium",
            "source":"xdg-current-desktop","probe_error":"Wayland registry did not arrive within 1s"})
    );
}

#[test]
fn desktop_signals_x11_profile_is_visible_in_status_without_a_namespace() {
    // X11 has no layer shell: the namespace is null, the source names the
    // session kind (decision `platform/x11-wayland-one-binary-runtime-choice`).
    let mut environment = Environment::none();
    environment.compositor = Some(Compositor::from(wlr_platform::CompositorDetection {
        profile: wlr_platform::CompositorProfile::X11,
        source: wlr_platform::ProfileSource::X11Display,
        probe_error: None,
        foreign_toplevel: false,
        window_tags: None,
        lock_notify: false,
    }));
    assert_eq!(
        Signals::new(environment).compositor_status(),
        json!({"profile":"x11","layer_namespace":null,"source":"x11-display","probe_error":null})
    );
}

#[test]
fn desktop_signals_idle_without_ext_idle_notify_is_unavailable_and_visible_in_status() {
    // A compositor with layer-shell but no ext-idle-notify (smithay anvil):
    // the idle thread binds the seat, fails on the notifier global and ends
    // with `unavailable`. The policy gets Unavailable (no reason), and status
    // shows the cause, which `global.idle` ("unknown") cannot.
    let unavailable = wlr_platform::IdleSnapshot {
        revision: 1,
        idle: None,
        state: "unavailable",
    };
    assert_eq!(idle_signal(&unavailable), Signal::Unavailable);
    assert_eq!(
        idle_status(Some(unavailable)),
        json!({"idle":null,"state":"unavailable"})
    );
    // Still connecting or lost: unknown, not unavailable.
    for state in ["starting", "disconnected"] {
        let snapshot = wlr_platform::IdleSnapshot {
            state,
            ..unavailable
        };
        assert_eq!(idle_signal(&snapshot), Signal::Unknown, "{state}");
    }
    let connected = wlr_platform::IdleSnapshot {
        revision: 2,
        idle: Some(true),
        state: "connected",
    };
    assert_eq!(idle_signal(&connected), Signal::Known(true));
    assert_eq!(
        idle_status(Some(connected)),
        json!({"idle":true,"state":"connected"})
    );
    // Not watched (no display here): null, like the lock.
    #[cfg(target_os = "linux")]
    let mut signals = Signals::new(Environment::none());
    #[cfg(target_os = "linux")]
    let waker = crate::wake::Waker::new().unwrap();
    #[cfg(target_os = "linux")]
    signals.sync(all_wanted(), &waker).unwrap();
    #[cfg(target_os = "linux")]
    assert_eq!(signals.idle_status(), Value::Null);
}

/// Session variables and the adapter they select.
type EnvironmentCase = (Vec<(&'static str, &'static str)>, Option<LayoutEndpoint>);

#[test]
fn desktop_signals_layout_adapter_follows_the_session_environment() {
    let hypr = ("HYPRLAND_INSTANCE_SIGNATURE", "abc123_1700000000_42");
    let runtime = ("XDG_RUNTIME_DIR", "/run/user/1000");
    let sway = ("SWAYSOCK", "/run/user/1000/sway-ipc.1000.42.sock");
    let niri = ("NIRI_SOCKET", "/run/user/1000/niri.sock");
    let kde = ("XDG_CURRENT_DESKTOP", "KDE");
    let kwin = |bus: &str| {
        LayoutEndpoint::Snapshot(Adapter::KWin {
            bus: PathBuf::from(bus),
            runtime: PathBuf::from("/run/user/1000/wallarium"),
        })
    };
    let cases: Vec<EnvironmentCase> = vec![
        (vec![], None),
        (
            vec![niri, sway, hypr, runtime],
            Some(LayoutEndpoint::Niri(PathBuf::from(niri.1))),
        ),
        (
            vec![sway, hypr, runtime],
            Some(LayoutEndpoint::Snapshot(Adapter::Sway(PathBuf::from(
                sway.1,
            )))),
        ),
        (
            vec![hypr, runtime],
            Some(LayoutEndpoint::Snapshot(Adapter::Hyprland(PathBuf::from(
                "/run/user/1000/hypr/abc123_1700000000_42",
            )))),
        ),
        // Empty variables are absent.
        (vec![("NIRI_SOCKET", ""), ("SWAYSOCK", "")], None),
        // The signature is one path component under an absolute runtime dir.
        (vec![("HYPRLAND_INSTANCE_SIGNATURE", ".."), runtime], None),
        (vec![("HYPRLAND_INSTANCE_SIGNATURE", "a/b"), runtime], None),
        (vec![hypr, ("XDG_RUNTIME_DIR", "relative")], None),
        (vec![hypr], None),
        // A KDE session: KWin over the session bus, the script in the
        // private runtime directory.
        (vec![kde, runtime], Some(kwin("/run/user/1000/bus"))),
        (
            vec![("XDG_CURRENT_DESKTOP", "X-Custom:kde"), runtime],
            Some(kwin("/run/user/1000/bus")),
        ),
        (
            vec![("KDE_SESSION_VERSION", "6"), runtime],
            Some(kwin("/run/user/1000/bus")),
        ),
        (
            vec![
                kde,
                runtime,
                (
                    "DBUS_SESSION_BUS_ADDRESS",
                    "unix:path=/tmp/dbus-session,guid=0123",
                ),
            ],
            Some(kwin("/tmp/dbus-session")),
        ),
        // No usable path in the address: the standard socket.
        (
            vec![
                kde,
                runtime,
                ("DBUS_SESSION_BUS_ADDRESS", "unix:abstract=/tmp/x"),
            ],
            Some(kwin("/run/user/1000/bus")),
        ),
        (vec![kde], None),
        (vec![kde, ("XDG_RUNTIME_DIR", "relative")], None),
        (vec![("XDG_CURRENT_DESKTOP", "ubuntu:GNOME"), runtime], None),
        // A compositor socket wins over the desktop name.
        (
            vec![kde, sway, runtime],
            Some(LayoutEndpoint::Snapshot(Adapter::Sway(PathBuf::from(
                sway.1,
            )))),
        ),
        (
            vec![kde, ("HYPRLAND_INSTANCE_SIGNATURE", ".."), runtime],
            None,
        ),
    ];
    for (pairs, expected) in cases {
        let var = |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| std::ffi::OsString::from(value))
        };
        assert_eq!(layout_from_vars(var), expected, "{pairs:?}");
    }
}

#[test]
fn desktop_signals_x11_session_reads_the_layout_over_ewmh() {
    let x11 = |display: &str| Some(LayoutEndpoint::Snapshot(Adapter::X11(display.to_owned())));
    let kde = ("XDG_CURRENT_DESKTOP", "KDE");
    let runtime = ("XDG_RUNTIME_DIR", "/run/user/1000");
    let cases: Vec<EnvironmentCase> = vec![
        (vec![("DISPLAY", ":0")], x11(":0")),
        (
            vec![("DISPLAY", ":0"), ("XDG_CURRENT_DESKTOP", "X-Cinnamon")],
            x11(":0"),
        ),
        // Plasma on X11: EWMH, not the KWin script (its surfaces are X11 windows).
        (vec![("DISPLAY", ":0"), kde, runtime], x11(":0")),
        // A stale compositor socket does not outrank the X11 session.
        (
            vec![("DISPLAY", ":1"), ("SWAYSOCK", "/run/user/1000/sway.sock")],
            x11(":1"),
        ),
        // A Wayland session exports DISPLAY for Xwayland: not X11.
        (
            vec![("DISPLAY", ":0"), ("WAYLAND_DISPLAY", "wayland-1")],
            None,
        ),
        (vec![("DISPLAY", ":0"), ("WAYLAND_SOCKET", "5")], None),
        (
            vec![
                ("DISPLAY", ":0"),
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("NIRI_SOCKET", "/run/user/1000/niri.sock"),
            ],
            Some(LayoutEndpoint::Niri(PathBuf::from(
                "/run/user/1000/niri.sock",
            ))),
        ),
        // Empty Wayland variables are absent.
        (vec![("DISPLAY", ":0"), ("WAYLAND_DISPLAY", "")], x11(":0")),
        // An unusable DISPLAY selects nothing.
        (vec![("DISPLAY", ":0\n")], None),
        (vec![("DISPLAY", "")], None),
    ];
    for (pairs, expected) in cases {
        let var = |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| std::ffi::OsString::from(value))
        };
        assert_eq!(layout_from_vars(var), expected, "{pairs:?}");
    }
}

#[test]
fn desktop_signals_x11_session_names_its_display_and_session_bus() {
    type Case = (
        Vec<(&'static str, &'static str)>,
        Option<(&'static str, Option<&'static str>)>,
    );
    let cases: Vec<Case> = vec![
        (
            vec![("DISPLAY", ":0"), ("XDG_RUNTIME_DIR", "/run/user/1000")],
            Some((":0", Some("/run/user/1000/bus"))),
        ),
        (
            vec![
                ("DISPLAY", ":1"),
                ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/tmp/dbus-x,guid=1"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ],
            Some((":1", Some("/tmp/dbus-x"))),
        ),
        // No usable session bus: the display still provides idle.
        (vec![("DISPLAY", ":0")], Some((":0", None))),
        (
            vec![("DISPLAY", ":0"), ("XDG_RUNTIME_DIR", "relative")],
            Some((":0", None)),
        ),
        // A Wayland session (Xwayland's DISPLAY) is not an X11 session.
        (
            vec![("DISPLAY", ":0"), ("WAYLAND_DISPLAY", "wayland-1")],
            None,
        ),
        (vec![("DISPLAY", ":0\n")], None),
        (vec![], None),
    ];
    for (pairs, expected) in cases {
        let var = |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| std::ffi::OsString::from(value))
        };
        let expected = expected.map(|(display, bus)| (display.to_owned(), bus.map(PathBuf::from)));
        assert_eq!(x11_session(var), expected, "{pairs:?}");
    }
}

#[test]
fn desktop_signals_idle_source_follows_the_session_and_the_compositor() {
    use wlr_platform::CompositorProfile::{Generic, KWin, Mutter};

    let wayland = ("WAYLAND_DISPLAY", "wayland-0");
    let runtime = ("XDG_RUNTIME_DIR", "/run/user/1000");
    let x11 = |display: &str| Some(IdleEndpoint::Desktop(IdleSource::X11(display.into())));
    let mutter = |bus: &str| Some(IdleEndpoint::Desktop(IdleSource::Mutter(bus.into())));
    for (pairs, profile, expected) in [
        (vec![], None, None),
        (vec![("DISPLAY", ":0")], None, x11(":0")),
        (
            vec![wayland, ("DISPLAY", ":0")],
            Some(Generic),
            Some(IdleEndpoint::Wayland),
        ),
        (
            vec![wayland, runtime],
            Some(KWin),
            Some(IdleEndpoint::Wayland),
        ),
        // Mutter has no `ext-idle-notify`.
        (
            vec![wayland, runtime],
            Some(Mutter),
            mutter("/run/user/1000/bus"),
        ),
        (vec![wayland], Some(Mutter), None),
    ] {
        let var = |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| std::ffi::OsString::from(value))
        };
        assert_eq!(select_idle(var, profile), expected, "{pairs:?} {profile:?}");
    }
}

#[test]
fn desktop_signals_gnome_layout_comes_from_the_extension() {
    let pairs = [
        ("WAYLAND_DISPLAY", "wayland-0"),
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        // Left in the user manager by an earlier sway session.
        ("SWAYSOCK", "/run/user/1000/sway-ipc.sock"),
    ];
    let var = |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| std::ffi::OsString::from(value))
    };
    assert_eq!(
        select_layout(var, Some(wlr_platform::CompositorProfile::Mutter), false),
        Some(LayoutEndpoint::Snapshot(Adapter::Gnome(
            "/run/user/1000/bus".into()
        )))
    );
}

#[test]
fn desktop_signals_lock_is_locked_when_logind_or_the_desktop_says_so() {
    use Signal::{Known, Unavailable, Unknown};
    let snapshot = |locked, watch| session_lock::Snapshot {
        revision: 1,
        locked,
        watch,
    };
    let cases = [
        (None, None, Unavailable),
        (Some(snapshot(Some(true), "logind")), None, Known(true)),
        (Some(snapshot(None, "no-session")), None, Unavailable),
        (Some(snapshot(None, "failed")), None, Unknown),
        // Nobody sets LockedHint in Cinnamon: the screensaver decides.
        (
            Some(snapshot(Some(false), "logind")),
            Some(snapshot(Some(true), "screensaver")),
            Known(true),
        ),
        (
            Some(snapshot(Some(true), "logind")),
            Some(snapshot(Some(false), "screensaver")),
            Known(true),
        ),
        (
            Some(snapshot(Some(false), "logind")),
            Some(snapshot(None, "no-screensaver")),
            Known(false),
        ),
        (
            Some(snapshot(None, "no-bus")),
            Some(snapshot(Some(false), "screensaver")),
            Known(false),
        ),
        (
            Some(snapshot(None, "no-bus")),
            Some(snapshot(None, "starting")),
            Unknown,
        ),
        (
            Some(snapshot(None, "no-session")),
            Some(snapshot(None, "no-screensaver")),
            Unavailable,
        ),
        (None, Some(snapshot(None, "no-bus")), Unavailable),
        // Hyprland: hyprlock locks, nobody sets LockedHint.
        (
            Some(snapshot(Some(false), "logind")),
            Some(snapshot(Some(true), "connected")),
            Known(true),
        ),
        (
            Some(snapshot(None, "no-session")),
            Some(snapshot(None, "disconnected")),
            Unknown,
        ),
        (None, Some(snapshot(None, "unavailable")), Unavailable),
    ];
    for (logind, desktop, expected) in cases {
        assert_eq!(
            lock_signal(logind, desktop),
            expected,
            "{logind:?} {desktop:?}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_signals_x11_session_also_watches_the_screensaver_for_the_lock() {
    let bus = FakeBus::start(true);
    let mut environment = Environment::none();
    environment.system_bus = Some((bus.path.clone(), "37".into()));
    // No session bus at that path: the screensaver watch reports no-bus.
    environment.desktop_lock = Some(LockEndpoint::Screensaver(temp("session-bus").join("bus")));
    let mut signals = Signals::new(environment);
    let waker = crate::wake::Waker::new().unwrap();
    let wants = Wants {
        locked: true,
        ..Wants::default()
    };
    signals.sync(wants, &waker).unwrap();
    assert_eq!(signals.running(), (false, false, true, false, false));
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    poll_until(&mut signals, &mut policy, |seen| {
        global(seen, Global::Locked) == Some(&Signal::Known(false))
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while signals.lock_status()["desktop"]["watch"] != "no-bus" {
        assert!(Instant::now() < deadline, "{}", signals.lock_status());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        signals.lock_status(),
        json!({"locked":false,"watch":"logind",
            "desktop":{"source":"screensaver","locked":null,"watch":"no-bus"}})
    );
    bus.set_locked(true);
    poll_until(&mut signals, &mut policy, |seen| {
        global(seen, Global::Locked) == Some(&Signal::Known(true))
    });
    signals.sync(Wants::default(), &waker).unwrap();
    assert_eq!(signals.running(), (false, false, false, false, false));
    assert_eq!(signals.lock_status(), Value::Null);
}

/// Audit p3: the factory of an OS without desktop adapters (every OS but
/// Linux) reaches nothing — no thread, no reason — and says so in status,
/// instead of trying Linux paths (logind, sysfs) that cannot answer.
#[test]
fn desktop_signals_unsupported_environment_starts_nothing_and_reports_unavailable() {
    #[cfg(target_os = "linux")]
    let environment = Environment::unsupported();
    #[cfg(not(target_os = "linux"))]
    let environment = Environment::detect();
    let mut signals = Signals::new(environment);
    let waker = crate::wake::Waker::new().unwrap();
    signals.sync(all_wanted(), &waker).unwrap();
    assert_eq!(signals.running(), (false, false, false, false, false));
    let mut forwarded = Vec::new();
    signals
        .poll(BTreeMap::new, |update| {
            forwarded.push(update);
            Ok(())
        })
        .unwrap();
    assert!(forwarded.is_empty(), "{forwarded:?}");
    assert_eq!(signals.layout_status()["stream"], "unavailable");
    assert_eq!(
        signals.power_supply_status(),
        json!({"power":null,"watch":"unavailable"})
    );
    assert_eq!(signals.compositor_status(), Value::Null);
    assert_eq!(signals.idle_status(), Value::Null);
    assert_eq!(signals.lock_status(), Value::Null);
    let mut policy = Policy::default();
    policy.configure(Mode::Auto).unwrap();
    assert_eq!(
        policy.decide("A", &OutputPower::default()).effect,
        Effect::Run
    );
}

/// The foreign-toplevel adapter is chosen by the factory only on a Wayland
/// display whose registry has the global, and never over a compositor IPC
/// or in an X11 session.
#[test]
fn desktop_signals_foreign_toplevel_is_chosen_only_with_its_global() {
    let foreign = Some(LayoutEndpoint::Snapshot(Adapter::ForeignToplevel));
    let wayland = ("WAYLAND_DISPLAY", "wayland-1");
    let sway = ("SWAYSOCK", "/run/user/1000/sway-ipc.sock");
    let cases = vec![
        (vec![wayland], true, foreign.clone()),
        (vec![("WAYLAND_SOCKET", "3")], true, foreign.clone()),
        // No global: nothing provides the layout.
        (vec![wayland], false, None),
        // A compositor IPC also reports occlusion: it wins.
        (
            vec![wayland, sway],
            true,
            Some(LayoutEndpoint::Snapshot(Adapter::Sway(PathBuf::from(
                sway.1,
            )))),
        ),
        // An X11 session reads EWMH; without a Wayland display no global.
        (
            vec![("DISPLAY", ":0")],
            true,
            Some(LayoutEndpoint::Snapshot(Adapter::X11(":0".into()))),
        ),
        (vec![], true, None),
    ];
    for (pairs, global, expected) in cases {
        let var = |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| std::ffi::OsString::from(value))
        };
        assert_eq!(
            select_layout(var, None, global),
            expected,
            "{pairs:?} {global}"
        );
    }
}

/// The place next to Plasma's desktop is held under KWin whatever the
/// session variables say, and never under another compositor.
#[test]
fn desktop_signals_plasma_endpoint_follows_the_compositor_profile() {
    use wlr_platform::CompositorProfile;
    let vars = |pairs: &'static [(&'static str, &'static str)]| {
        move |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| std::ffi::OsString::from(value))
        }
    };
    let session = vars(&[
        ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ("XDG_CURRENT_DESKTOP", "KDE"),
    ]);
    assert_eq!(
        plasma(session, Some(CompositorProfile::KWin)),
        Some(wlr_platform::desktop::PlasmaEndpoint {
            bus: "/run/user/1000/bus".into(),
            runtime: "/run/user/1000/wallarium".into(),
        })
    );
    assert_eq!(plasma(session, Some(CompositorProfile::Generic)), None);
    assert_eq!(plasma(session, None), None);
    assert_eq!(plasma(vars(&[]), Some(CompositorProfile::KWin)), None);
}
