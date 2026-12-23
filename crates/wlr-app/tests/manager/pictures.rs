//! Pictures for subscribers: when one is taken, of which wallpaper, and what
//! stays on disk. The display process is played by the test.
use serde_json::json;

use super::*;

const SHOWER: Ticket = Ticket {
    request: 1,
    connection: 1,
};

fn assignment(output: &str, project: &str) -> Assignment {
    crate::config::Config::parse(
        &serde_json::to_vec(
            &json!({"version":11,"assignments":[{"output":output,"project":project}]}),
        )
        .unwrap(),
    )
    .unwrap()
    .assignments
    .remove(0)
}

/// Pictures with a directory of their own and a clock the test moves.
struct Bench {
    pictures: Pictures,
    directory: tempfile::TempDir,
    now: Instant,
}

impl Bench {
    fn new() -> Self {
        let mut pictures = Pictures::default();
        pictures.want(Some(1));
        Self {
            pictures,
            directory: tempfile::tempdir().unwrap(),
            now: Instant::now(),
        }
    }

    fn show(&mut self, shown: &[(&Assignment, Ticket)]) {
        self.pictures.observe(shown.iter().copied(), self.now);
    }

    fn after(&mut self, wait: Duration) -> Vec<StillRequest> {
        self.now += wait;
        if !self.pictures.due(self.now) {
            return Vec::new();
        }
        self.pictures.ask(self.directory.path(), self.now)
    }

    /// The display process saves the picture.
    fn save(&mut self, request: &StillRequest) {
        fs::write(&request.path, &request.output).unwrap();
        self.pictures.answered(request.id, None);
    }

    fn files(&self) -> usize {
        fs::read_dir(self.directory.path()).unwrap().count()
    }
}

/// Of three changes within a second only the last gets a picture, once; the
/// same wallpaper coming back later gets no other.
#[test]
fn the_last_of_several_changes_gets_the_picture() {
    let mut bench = Bench::new();
    for project in ["/w/a", "/w/b", "/w/c"] {
        bench.show(&[(&assignment("DP-1", project), SHOWER)]);
        assert!(bench.after(SETTLE / 2).is_empty(), "{project}");
    }
    let [request] = bench.after(SETTLE / 2).try_into().unwrap();
    assert!(bench.pictures.shown().is_empty(), "not saved yet");
    bench.save(&request);
    let Event::WallpaperShown {
        output,
        project,
        picture,
        ..
    } = &bench.pictures.shown()["DP-1"]
    else {
        panic!("a wallpaper-shown event");
    };
    assert_eq!(
        (output.as_str(), project.as_path()),
        ("DP-1", Path::new("/w/c"))
    );
    assert_eq!(picture.as_ref(), Some(&request.path));

    // Its process restarted; the picture still holds.
    let restarted = Ticket {
        request: 2,
        ..SHOWER
    };
    bench.show(&[(&assignment("DP-1", "/w/c"), restarted)]);
    assert!(bench.after(SETTLE).is_empty());
    assert_eq!(bench.pictures.shown().len(), 1);
}

/// Without a subscriber nothing is taken and no timer runs. The first one gets
/// a picture of a settled wallpaper at once, and anew if its file has gone.
#[test]
fn nothing_is_taken_until_somebody_asks() {
    let mut bench = Bench::new();
    bench.pictures.want(None);
    let shown = assignment("DP-1", "/w/a");
    bench.show(&[(&shown, SHOWER)]);
    assert!(bench.after(SETTLE * 5).is_empty());
    assert_eq!(bench.pictures.deadline(), None);
    bench.pictures.want(Some(1));
    let [request] = bench.after(Duration::ZERO).try_into().unwrap();
    bench.save(&request);

    bench.pictures.want(Some(2));
    assert!(bench.after(SETTLE).is_empty(), "the picture is there");
    fs::remove_file(&request.path).unwrap();
    // Another subscriber beside the first one.
    bench.pictures.want(Some(3));
    assert!(bench.pictures.shown().is_empty());
    assert_eq!(bench.after(Duration::ZERO).len(), 1);
}

/// A monitor unplugged and back, or a display process that died and was
/// started again, shows the wallpaper it had: no new event, no new file. Only
/// another wallpaper there ends the picture.
#[test]
fn a_picture_outlives_its_monitor_and_its_process() {
    let mut bench = Bench::new();
    let shown = assignment("DP-1", "/w/a");
    bench.show(&[(&shown, SHOWER)]);
    let [request] = bench.after(SETTLE).try_into().unwrap();
    bench.save(&request);
    let before = bench.pictures.shown();
    let next = Ticket {
        request: 2,
        ..SHOWER
    };
    for shower in [SHOWER, next] {
        bench.show(&[]);
        assert!(bench.after(SETTLE).is_empty());
        assert_eq!(bench.pictures.shown(), before, "the event stays in force");
        bench.show(&[(&shown, shower)]);
        assert!(bench.after(SETTLE).is_empty(), "not taken again");
        assert_eq!(bench.pictures.shown(), before);
    }
    bench.show(&[]);
    bench.show(&[(&assignment("DP-1", "/w/b"), next)]);
    assert!(bench.pictures.shown().is_empty());
    assert_eq!(bench.after(SETTLE).len(), 1);
}

/// An answer of a process that no longer shows the wallpaper is not taken for
/// one of the process that does.
#[test]
fn answers_belong_to_the_wallpaper_and_process_asked() {
    let mut bench = Bench::new();
    let (first, second) = (assignment("DP-1", "/w/a"), assignment("DP-1", "/w/b"));
    bench.show(&[(&first, SHOWER)]);
    let [stale] = bench.after(SETTLE).try_into().unwrap();
    bench.show(&[(&second, SHOWER)]);
    bench.save(&stale);
    assert!(bench.pictures.shown().is_empty());
    let [lost] = bench.after(SETTLE).try_into().unwrap();
    // The process died before it answered: its successor is asked again.
    let next = Ticket {
        request: 2,
        ..SHOWER
    };
    bench.show(&[(&second, next)]);
    let [asked] = bench.after(SETTLE).try_into().unwrap();
    assert_eq!(asked.path, lost.path, "one path for one wallpaper");
    assert_ne!(asked.id, lost.id);
    bench
        .pictures
        .answered(asked.id, Some("no GPU memory".into()));
    let shown = bench.pictures.shown();
    assert!(matches!(&shown["DP-1"],
        Event::WallpaperShown { picture: None, reason: Some(reason), .. }
            if reason == "no GPU memory"));
    assert!(bench.after(SETTLE).is_empty(), "a refusal is not repeated");
}

/// Each output has a picture of its own; a property makes another picture. What
/// is on screen stays on disk however many changes the others see.
#[test]
fn pictures_in_use_stay_and_old_ones_go() {
    let mut bench = Bench::new();
    let still = assignment("DP-1", "/w/still");
    let mut first = None;
    for index in 0..SPARE + 6 {
        let mut other = assignment("DP-2", "/w/other");
        other.properties.insert(
            "speed".into(),
            wlr_content::PropertyValue::Number(index as f64),
        );
        bench.show(&[(&still, SHOWER), (&other, SHOWER)]);
        for request in bench.after(SETTLE) {
            bench.save(&request);
            if request.output == "DP-1" {
                first = Some(request.path);
            }
        }
    }
    assert_eq!(bench.files(), SPARE + 2, "two on screen and the spare ones");
    assert!(
        first.unwrap().exists(),
        "the longest shown one is the oldest file"
    );
}

/// The manager's part: the process on screen is asked over its wire and its
/// answer reaches the subscriber.
#[test]
fn the_showing_process_is_asked_and_the_subscriber_told() {
    use crate::manager_runtime::{control::Hub, receive, send, tests::Fixture};
    let wait = Duration::from_secs(20);
    let mut fixture = Fixture::new();
    let (mut worker, mut peer) = fixture.cpu_worker("A");
    worker.stage = Stage::Active;
    let server = &mut fixture.server;
    let hub = std::sync::Arc::new(Hub::new(crate::manager_runtime::control::initial_snapshot(
        server,
    )));
    server.hub = Some(std::sync::Arc::clone(&hub));
    server.active.insert("A".into(), worker);
    server
        .state
        .outputs
        .entry("A".into())
        .or_default()
        .confirmed = Some(assignment("A", "/w/a"));
    server.poll_pictures();
    assert_eq!(server.picture_deadline(), None, "nobody asks");

    let subscription = hub.subscribe(true).unwrap();
    server.pictures.screens.get_mut("A").unwrap().since -= SETTLE;
    server.poll_pictures();
    peer.set_read_timeout(Some(wait)).unwrap();
    let asked = receive(&mut peer, 1 << 20).unwrap();
    assert_eq!(asked["command"], "save-still", "{asked}");
    let request = StillRequest::parse(&asked["still"]).unwrap();
    let ticket = server.active["A"].ticket;
    send(
        &mut peer,
        &json!({"event":"still","id":request.id,"error":null,
            "request":ticket.request,"connection":ticket.connection}),
    )
    .unwrap();
    let limit = Instant::now() + wait;
    while server.pictures.shown().is_empty() {
        assert!(Instant::now() < limit, "the answer was not taken");
        server.poll_workers().unwrap();
    }
    drop(subscription);
}
