//! The output watch across a compositor played by the test, on a listening
//! socket that outlives it like the one of KWin's wrapper.

use std::time::Duration;

use super::{OutputWatch, OutputsSnapshot, WatchedOutputs};
use crate::fake_compositor::{Compositor, Display, WAIT, eventually, last_word, string};

/// Announces one output called `name`.
fn announce(compositor: &mut Compositor, name: &str) {
    compositor.advertise(&[("wl_output", 4)]);
    // The client binds the output and closes the round, in either order.
    let mut output = None;
    let mut round = None;
    while output.is_none() || round.is_none() {
        let (object, opcode, arguments) = compositor.request();
        let id = last_word(&arguments);
        match (object, opcode) {
            (1, 0) => round = Some(id),
            _ => output = Some(id),
        }
    }
    let output = output.unwrap();
    // mode (current), name, done.
    let mode = [1_u32, 1920, 1080, 60_000].map(u32::to_ne_bytes).concat();
    compositor.event(output, 1, &mode);
    compositor.event(output, 4, &string(name));
    compositor.event(output, 2, &[]);
    compositor.done(round.unwrap());
}

fn names(snapshot: &OutputsSnapshot) -> Option<Vec<String>> {
    match &snapshot.outputs {
        WatchedOutputs::Connected(outputs) => {
            Some(outputs.iter().map(|output| output.name.clone()).collect())
        }
        WatchedOutputs::Unknown | WatchedOutputs::CompositorLost | WatchedOutputs::SessionOver => {
            None
        }
    }
}

fn wait_for(watch: &OutputWatch, name: &str) {
    eventually(name, || {
        (names(&watch.snapshot())? == [name.to_owned()]).then_some(())
    });
}

fn wait_lost(watch: &OutputWatch) {
    eventually("the loss is published", || {
        (watch.snapshot().outputs == WatchedOutputs::CompositorLost).then_some(())
    });
}

#[test]
fn output_watch_connects_again_to_a_compositor_started_again() {
    let display = Display::new("output-watch-restart");
    let watch = OutputWatch::watch(display.session(), None).expect("watch");
    let mut compositor = display.accept();
    announce(&mut compositor, "DP-1");
    wait_for(&watch, "DP-1");
    for name in ["DP-2", "DP-3"] {
        drop(compositor);
        // Connected again, but the new compositor has not answered yet.
        compositor = display.accept();
        wait_lost(&watch);
        announce(&mut compositor, name);
        wait_for(&watch, name);
    }
    drop(watch);
}

/// A compositor that ends right after every start: the watch reaches the
/// listener at once, but does not speak on the new connection for a while.
#[test]
fn output_watch_pauses_between_short_connections() {
    let display = Display::new("output-watch-pause");
    let watch = OutputWatch::watch(display.session(), None).expect("watch");
    drop(display.accept());
    let mut next = display.accept();
    next.0
        .set_read_timeout(Some(Duration::from_millis(300)))
        .expect("read timeout");
    let error = std::io::Read::read(&mut next.0, &mut [0]).expect_err("the watch pauses");
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    next.0.set_read_timeout(Some(WAIT)).expect("read timeout");
    announce(&mut next, "DP-1");
    wait_for(&watch, "DP-1");
}

/// The answer does not wait for the thread, which here never gets to read.
#[test]
fn output_watch_knows_of_the_loss_before_its_thread() {
    let (client, server) = std::os::unix::net::UnixStream::pair().expect("socket pair");
    let connection = wayland_client::Connection::from_socket(client).expect("connection");
    let (stop, _stopped) = std::os::unix::net::UnixStream::pair().expect("stop");
    let shown = OutputsSnapshot {
        revision: 1,
        outputs: WatchedOutputs::Connected(Vec::new()),
    };
    let watch = OutputWatch {
        stop,
        join: None,
        latest: std::sync::Arc::new(std::sync::Mutex::new(super::Latest {
            snapshot: shown.clone(),
            connection: Some(connection),
        })),
    };
    assert_eq!(watch.snapshot(), shown);
    drop(server);
    let lost = OutputsSnapshot {
        revision: 1,
        outputs: WatchedOutputs::CompositorLost,
    };
    assert_eq!(watch.snapshot(), lost);
    let stored = watch.latest.lock().unwrap().snapshot.clone();
    assert_eq!(stored, shown, "the change is left to the thread");
}

/// Whoever asks first does not take the wake away: the thread still publishes
/// the loss and wakes the manager for it.
#[test]
fn output_watch_wakes_for_a_loss_that_was_asked_about_first() {
    struct Wakes(std::sync::atomic::AtomicUsize);
    impl std::task::Wake for Wakes {
        fn wake(self: std::sync::Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let display = Display::new("output-watch-asked");
    let wakes = std::sync::Arc::new(Wakes(0.into()));
    let waker = std::task::Waker::from(std::sync::Arc::clone(&wakes));
    let watch = OutputWatch::watch(display.session(), Some(waker)).expect("watch");
    let mut compositor = display.accept();
    announce(&mut compositor, "DP-1");
    wait_for(&watch, "DP-1");
    let count = || wakes.0.load(std::sync::atomic::Ordering::SeqCst);
    eventually("the outputs wake", || (count() == 1).then_some(()));
    // The lock holds the thread back until the question is answered.
    let held = watch.latest.lock().unwrap();
    drop(compositor);
    let connection = held.connection.clone().unwrap();
    eventually("the kernel knows", || {
        crate::wayland_watch::hung_up(&connection).then_some(())
    });
    assert_eq!(held.now().outputs, WatchedOutputs::CompositorLost);
    drop(held);
    eventually("the loss wakes", || (count() == 2).then_some(()));
    let published = watch.latest.lock().unwrap().snapshot.clone();
    assert_eq!(published.outputs, WatchedOutputs::CompositorLost);
    assert_eq!(published.revision, 2);
}

#[test]
fn output_watch_ends_with_the_session() {
    let mut display = Display::new("output-watch-end");
    let watch = OutputWatch::watch(display.session(), None).expect("watch");
    let mut compositor = display.accept();
    announce(&mut compositor, "DP-1");
    wait_for(&watch, "DP-1");
    display.end_session();
    drop(compositor);
    eventually("the end is published", || {
        (watch.snapshot().outputs == WatchedOutputs::SessionOver).then_some(())
    });
    let thread = watch.join.as_ref().unwrap();
    eventually("the watch ends", || thread.is_finished().then_some(()));
}

/// A refusal is this client's fault: connecting again would repeat it.
#[test]
fn output_watch_does_not_repeat_a_refused_connection() {
    let display = Display::new("output-watch-refused");
    let watch = OutputWatch::watch(display.session(), None).expect("watch");
    let mut compositor = display.accept();
    announce(&mut compositor, "DP-1");
    wait_for(&watch, "DP-1");
    compositor.refuse();
    drop(compositor);
    eventually("the watch fails", || {
        (watch.snapshot().outputs == WatchedOutputs::Unknown).then_some(())
    });
    display.assert_quiet(Duration::from_millis(100));
}

/// Neither a compositor that never answers nor the pause between two
/// connections holds up the end of the watch.
#[test]
fn output_watch_stops_while_the_compositor_starts() {
    let display = Display::new("output-watch-stop");
    let watch = OutputWatch::watch(display.session(), None).expect("watch");
    drop(display.accept());
    let _silent = display.accept();
    let (stopped, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(watch);
        let _ = stopped.send(());
    });
    seen.recv_timeout(WAIT).expect("the watch stops");
}
