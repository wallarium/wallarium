//! Mutter's idle monitor on a fake session bus.
use super::super::shell_feed::{
    Address,
    fake::{Answer, FakeSessionBus, OWNER},
};
use super::super::sway::tests::{temp_dir, wait_until};
use super::super::{IdleSource, IdleWatch};
use super::*;
use std::{fs, sync::mpsc};

const IDLE: u32 = 7;
const MUTTER: Address = Address {
    name: NAME,
    path: PATH,
    interface: NAME,
};

/// A bus whose Mutter gives the idle watch the id [`IDLE`] and active watches
/// the ids after it, and reports every idle interval asked for.
fn mutter(path: &Path) -> (FakeSessionBus, mpsc::Receiver<u64>) {
    let (sent, intervals) = mpsc::channel();
    let mut next = IDLE;
    let bus = FakeSessionBus::start(
        path,
        MUTTER,
        true,
        Box::new(move |call| {
            assert_eq!(call.path.as_deref(), Some(PATH));
            let id = match call.member.as_deref() {
                Some("AddIdleWatch") => {
                    sent.send(call.uint64().unwrap()).unwrap();
                    IDLE
                }
                Some("AddUserActiveWatch") => {
                    next += 1;
                    next
                }
                other => panic!("unexpected call {other:?}"),
            };
            let mut body = Writer::default();
            body.u32(id);
            Some(Answer::Return("u", body.bytes))
        }),
    );
    (bus, intervals)
}

#[test]
fn desktop_mutter_idle_follows_the_watches() {
    let directory = temp_dir("mutter-idle");
    let path = directory.join("bus");
    let (bus, intervals) = mutter(&path);
    let watch = IdleWatch::start(IdleSource::Mutter(path), Duration::from_secs(90), None).unwrap();
    let idle = |expected| watch.snapshot().idle == Some(expected);
    wait_until("connected", || idle(false));
    assert_eq!(intervals.recv().unwrap(), 90_000);
    let fired = |sender: &str, id| bus.signal_u32(sender, (PATH, NAME, "WatchFired"), id);
    let active_watches = || {
        bus.seen(|seen| {
            seen.calls
                .iter()
                .filter(|call| *call == "AddUserActiveWatch")
                .count()
        })
    };

    for round in 1..=2 {
        fired(OWNER, IDLE);
        wait_until("idle", || idle(true));
        wait_until("active watch", || active_watches() == round as usize);
        // Another client's signal and an old watch change nothing.
        fired(":1.99", IDLE + round);
        fired(OWNER, IDLE + round - 1);
        fired(OWNER, IDLE + round);
        wait_until("active", || idle(false));
    }
    assert_eq!(watch.snapshot().state, "connected");
    drop(watch);
    drop(bus);
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn desktop_mutter_idle_without_mutter_is_unavailable() {
    let directory = temp_dir("mutter-idle-none");
    let path = directory.join("bus");
    let bus = FakeSessionBus::start(&path, MUTTER, false, Box::new(|_| Some(Answer::Refuse)));
    let watch = IdleWatch::start(IdleSource::Mutter(path), Duration::from_secs(90), None).unwrap();
    wait_until("unavailable", || watch.snapshot().state == "unavailable");
    assert_eq!(watch.snapshot().idle, None);
    drop(watch);
    drop(bus);
    let _ = fs::remove_dir_all(directory);
}
