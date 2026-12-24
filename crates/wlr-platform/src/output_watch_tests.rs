//! The output watch across a compositor played by the test, on a listening
//! socket that outlives it like the one of KWin's wrapper.

use std::time::Duration;

use super::{DisplayError, DisplaySession, OutputWatch, OutputsSnapshot, Protocol, WatchedOutputs};
use crate::fake_compositor::{Compositor, Display, WAIT, eventually, last_word, string};
use crate::fake_x_server::{Answer, XServer};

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
    let watch = OutputWatch::watch(display.session(), None, || {}).expect("watch");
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
    let watch = OutputWatch::watch(display.session(), None, || {}).expect("watch");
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
    let shown = OutputsSnapshot {
        revision: 1,
        outputs: WatchedOutputs::Connected(Vec::new()),
    };
    let watch = OutputWatch {
        thread: None,
        latest: std::sync::Arc::new(std::sync::Mutex::new(super::Latest {
            snapshot: shown.clone(),
            connection: Some(client),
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
    let watch = OutputWatch::watch(display.session(), Some(waker), || {}).expect("watch");
    let mut compositor = display.accept();
    announce(&mut compositor, "DP-1");
    wait_for(&watch, "DP-1");
    let count = || wakes.0.load(std::sync::atomic::Ordering::SeqCst);
    eventually("the outputs wake", || (count() == 1).then_some(()));
    // The lock holds the thread back until the question is answered.
    let held = watch.latest.lock().unwrap();
    drop(compositor);
    let connection = held.connection.as_ref().unwrap();
    eventually("the kernel knows", || {
        crate::wayland_watch::hung_up(connection).then_some(())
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
    let (over, ended) = std::sync::mpsc::channel();
    let watch = OutputWatch::watch(display.session(), None, move || {
        let _ = over.send(());
    });
    let watch = watch.expect("watch");
    let mut compositor = display.accept();
    announce(&mut compositor, "DP-1");
    wait_for(&watch, "DP-1");
    display.end_session();
    assert!(ended.try_recv().is_err());
    drop(compositor);
    ended.recv_timeout(WAIT).expect("the end is told");
    eventually("the end is published", || {
        (watch.snapshot().outputs == WatchedOutputs::SessionOver).then_some(())
    });
    let thread = watch.thread.as_ref().unwrap();
    eventually("the watch ends", || thread.join.is_finished().then_some(()));
}

/// A session that ends right after it began, while the watch still pauses: a
/// compositor closes its clients first and its socket a moment later.
#[test]
fn output_watch_sees_the_end_of_a_short_session_at_once() {
    let mut display = Display::new("output-watch-short");
    let watch = OutputWatch::watch(display.session(), None, || {}).expect("watch");
    drop(display.accept());
    let queued = display.accept();
    std::thread::sleep(Duration::from_millis(50));
    let ended = std::time::Instant::now();
    display.end_session();
    drop(queued);
    eventually("the end is published", || {
        (watch.snapshot().outputs == WatchedOutputs::SessionOver).then_some(())
    });
    assert!(ended.elapsed() < Duration::from_millis(500));
}

/// A refusal is this client's fault: asking again would repeat it. The next
/// connection asks nothing and still learns that the session is over.
#[test]
fn output_watch_sees_the_session_end_after_a_refusal() {
    let mut display = Display::new("output-watch-refused");
    let watch = OutputWatch::watch(display.session(), None, || {}).expect("watch");
    let mut compositor = display.accept();
    announce(&mut compositor, "DP-1");
    wait_for(&watch, "DP-1");
    compositor.refuse();
    drop(compositor);
    eventually("the refusal is published", || {
        (watch.snapshot().outputs == WatchedOutputs::Unknown).then_some(())
    });
    let mut silent = display.accept();
    silent
        .0
        .set_read_timeout(Some(Duration::from_millis(1300)))
        .expect("read timeout");
    let error = std::io::Read::read(&mut silent.0, &mut [0]).expect_err("nothing is asked");
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    display.end_session();
    drop(silent);
    eventually("the end is published", || {
        (watch.snapshot().outputs == WatchedOutputs::SessionOver).then_some(())
    });
}

/// The compositor that refused is replaced: the new one is asked again.
#[test]
fn output_watch_asks_the_next_compositor_after_a_refusal() {
    let display = Display::new("output-watch-refused-once");
    let watch = OutputWatch::watch(display.session(), None, || {}).expect("watch");
    let mut compositor = display.accept();
    announce(&mut compositor, "DP-1");
    wait_for(&watch, "DP-1");
    compositor.refuse();
    drop(compositor);
    drop(display.accept());
    let mut next = display.accept();
    announce(&mut next, "DP-2");
    wait_for(&watch, "DP-2");
}

/// A watch that is told to stop says nothing about the session.
#[test]
fn output_watch_that_is_stopped_does_not_end_the_session() {
    let display = Display::new("output-watch-stopped");
    let watch = OutputWatch::watch(display.session(), None, || {}).expect("watch");
    let mut compositor = display.accept();
    announce(&mut compositor, "DP-1");
    wait_for(&watch, "DP-1");
    let latest = std::sync::Arc::clone(&watch.latest);
    drop(watch);
    let last = latest.lock().unwrap().snapshot.clone();
    assert_eq!(names(&last), Some(vec!["DP-1".to_owned()]));
}

/// Nobody listened from the start: a service started again by systemd after
/// its session, say.
#[test]
fn output_watch_of_a_dead_display_says_the_session_is_over() {
    let socket = std::env::temp_dir().join("wlr-output-watch-absent/wayland-0");
    let gone = DisplaySession::connect(socket, Protocol::Wayland);
    assert!(matches!(gone, Err(DisplayError::Gone(_))));
    let snapshot = OutputWatch::over().snapshot();
    assert_eq!(snapshot.outputs, WatchedOutputs::SessionOver);
    assert_eq!(snapshot.revision, 1, "the first look sees it");
}

/// Neither a compositor that never answers nor the pause between two
/// connections holds up the end of the watch.
#[test]
fn output_watch_stops_while_the_compositor_starts() {
    let display = Display::new("output-watch-stop");
    let watch = OutputWatch::watch(display.session(), None, || {}).expect("watch");
    drop(display.accept());
    let _silent = display.accept();
    let (stopped, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(watch);
        let _ = stopped.send(());
    });
    seen.recv_timeout(WAIT).expect("the watch stops");
}

const X11: Protocol = Protocol::X11 {
    display: 0,
    screen: 0,
};

#[test]
fn output_watch_follows_the_outputs_of_an_x_server() {
    let mut display = Display::new("output-watch-x11");
    let watch = OutputWatch::watch(display.session_of(X11), None, || {}).expect("watch");
    let server = XServer::serve(display.accept_stream(), Answer::Accept, &["eDP-1"]);
    wait_for(&watch, "eDP-1");
    server.replug(&["HDMI-1"]);
    wait_for(&watch, "HDMI-1");
    let WatchedOutputs::Connected(outputs) = watch.snapshot().outputs else {
        panic!("connected outputs");
    };
    let logical = outputs[0].logical.expect("a CRTC has a place");
    assert_eq!((logical.width, logical.height), (1920, 1080));
    // A client the server drops while it goes on is no end of the session.
    drop(server);
    let server = XServer::serve(display.accept_stream(), Answer::Accept, &["DP-2"]);
    wait_for(&watch, "DP-2");
    display.end_session();
    drop(server);
    eventually("the end is published", || {
        (watch.snapshot().outputs == WatchedOutputs::SessionOver).then_some(())
    });
}

/// A wrong XAUTHORITY: the session lives, and its end is still seen.
#[test]
fn output_watch_refused_by_an_x_server_is_not_the_end_of_the_session() {
    let mut display = Display::new("output-watch-x11-refused");
    let watch = OutputWatch::watch(display.session_of(X11), None, || {}).expect("watch");
    drop(XServer::serve(display.accept_stream(), Answer::Refuse, &[]));
    let silent = display.accept_stream();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(watch.snapshot().outputs, WatchedOutputs::Unknown);
    display.end_session();
    drop(silent);
    eventually("the end is published", || {
        (watch.snapshot().outputs == WatchedOutputs::SessionOver).then_some(())
    });
}

/// `/tmp` was cleaned up: the server goes on listening on the abstract socket.
#[test]
fn output_watch_survives_the_deleted_socket_file_of_an_x_server() {
    let mut display = Display::new("output-watch-x11-file");
    let watch = OutputWatch::watch(display.session_of(X11), None, || {}).expect("watch");
    let server = XServer::serve(display.accept_stream(), Answer::Accept, &["DP-1"]);
    wait_for(&watch, "DP-1");
    display.only_abstract();
    drop(server);
    let server = XServer::serve(display.accept_stream(), Answer::Accept, &["DP-2"]);
    wait_for(&watch, "DP-2");
    display.end_session();
    drop(server);
    eventually("the end is published", || {
        (watch.snapshot().outputs == WatchedOutputs::SessionOver).then_some(())
    });
}

/// A display manager resets its X server for the next session: the process and
/// the socket stay, the authorization does not.
#[test]
fn output_watch_ends_when_the_x_server_is_reset_for_another_session() {
    let display = Display::new("output-watch-x11-reset");
    let watch = OutputWatch::watch(display.session_of(X11), None, || {}).expect("watch");
    let server = XServer::serve(display.accept_stream(), Answer::Accept, &["DP-1"]);
    wait_for(&watch, "DP-1");
    drop(server);
    drop(XServer::serve(display.accept_stream(), Answer::Refuse, &[]));
    eventually("the end is published", || {
        (watch.snapshot().outputs == WatchedOutputs::SessionOver).then_some(())
    });
}

/// A server without room refuses anybody, and closes connections that stay
/// silent: then the watch asks again.
#[test]
fn output_watch_asks_an_x_server_again_that_had_no_room() {
    let display = Display::new("output-watch-x11-room");
    let watch = OutputWatch::watch(display.session_of(X11), None, || {}).expect("watch");
    let server = XServer::serve(display.accept_stream(), Answer::Accept, &["DP-1"]);
    wait_for(&watch, "DP-1");
    drop(server);
    drop(XServer::serve(display.accept_stream(), Answer::NoRoom, &[]));
    drop(display.accept_stream());
    let _server = XServer::serve(display.accept_stream(), Answer::Accept, &["DP-2"]);
    wait_for(&watch, "DP-2");
}

/// The server takes no connections for a while. Neither the start nor the end
/// of the watch waits for it.
#[test]
fn output_watch_waits_for_room_in_the_queue_of_the_display() {
    let display = Display::with_little_room("output-watch-queue");
    let waiting = display.session();
    let watch = OutputWatch::watch(display.session(), None, || {}).expect("watch");
    drop(OutputWatch::watch(display.session(), None, || {}).expect("another watch"));
    assert_eq!(watch.snapshot().outputs, WatchedOutputs::Unknown);
    drop(display.accept());
    let mut compositor = display.accept();
    announce(&mut compositor, "DP-1");
    wait_for(&watch, "DP-1");
    drop(waiting);
}

/// A server another client has grabbed answers nobody.
#[test]
fn output_watch_stops_while_the_x_server_is_silent() {
    let display = Display::new("output-watch-x11-silent");
    let watch = OutputWatch::watch(display.session_of(X11), None, || {}).expect("watch");
    let _silent = display.accept_stream();
    std::thread::sleep(Duration::from_millis(50));
    let (stopped, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(watch);
        let _ = stopped.send(());
    });
    seen.recv_timeout(WAIT).expect("the watch stops");
}
