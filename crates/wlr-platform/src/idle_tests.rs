//! The idle monitor against a compositor played by the test.

use std::time::Duration;

use super::{IdleMonitor, IdleSnapshot};
use crate::fake_compositor::{Compositor, Display, eventually, last_word};

const GLOBALS: &[(&str, u32)] = &[("wl_seat", 9), ("ext_idle_notifier_v1", 2)];

fn start(display: &Display) -> IdleMonitor {
    let session = display.session();
    IdleMonitor::watch(move || Ok(session), Duration::from_secs(90), None).expect("monitor")
}

/// Takes the binds and the subscription; returns the notification object.
fn subscription(compositor: &mut Compositor) -> u32 {
    compositor.advertise(GLOBALS);
    compositor.bind(7);
    let notifier = compositor.bind(8);
    let (object, opcode, arguments) = compositor.request();
    assert_eq!((object, opcode), (notifier, 1));
    assert_eq!(arguments[4..8], 90_000_u32.to_ne_bytes());
    let _ = last_word(&arguments);
    u32::from_ne_bytes(arguments[..4].try_into().unwrap())
}

fn wait_for(monitor: &IdleMonitor, idle: Option<bool>, state: &str) {
    eventually(state, || {
        let IdleSnapshot {
            idle: seen,
            state: now,
            ..
        } = monitor.snapshot();
        ((seen, now) == (idle, state)).then_some(())
    });
}

#[test]
fn idle_monitor_asks_a_compositor_started_again() {
    let display = Display::new("idle-restart");
    let monitor = start(&display);
    let mut compositor = display.accept();
    for _ in 0..2 {
        let notification = subscription(&mut compositor);
        wait_for(&monitor, Some(false), "connected");
        compositor.event(notification, 0, &[]);
        wait_for(&monitor, Some(true), "connected");
        // Idle before the crash says nothing about the new compositor.
        drop(compositor);
        wait_for(&monitor, None, "disconnected");
        compositor = display.accept();
    }
}

#[test]
fn idle_monitor_without_the_protocol_is_unavailable() {
    let display = Display::new("idle-missing");
    let monitor = start(&display);
    let mut compositor = display.accept();
    compositor.advertise(&[("wl_seat", 9)]);
    wait_for(&monitor, None, "unavailable");
    display.assert_quiet(Duration::from_millis(100));
}

/// Refused once, the monitor does not ask this compositor again.
#[test]
fn idle_monitor_asks_the_next_compositor_after_a_refusal() {
    let display = Display::new("idle-refused");
    let monitor = start(&display);
    let mut compositor = display.accept();
    subscription(&mut compositor);
    wait_for(&monitor, Some(false), "connected");
    compositor.refuse();
    drop(compositor);
    wait_for(&monitor, None, "disconnected");
    drop(display.accept());
    let mut next = display.accept();
    subscription(&mut next);
    wait_for(&monitor, Some(false), "connected");
}
