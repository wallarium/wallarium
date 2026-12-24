use super::*;
use crate::{CefMediaPlayback, CefMediaSnapshot};
use std::rc::Rc;

fn encoded(revision: u64, playback: CefMediaPlayback) -> Encoded {
    Encoded {
        revision,
        bytes: CefMediaSnapshot {
            enabled: true,
            playback,
            ..Default::default()
        }
        .encode(revision)
        .unwrap(),
    }
}

fn snapshot(revision: u64, playback: CefMediaPlayback) -> Snapshot {
    Snapshot::decode(&encoded(revision, playback).bytes, revision).unwrap()
}

fn given(due: Due) -> Arc<Snapshot> {
    match due {
        Due::Part(snapshot, _) => snapshot,
        Due::Held => panic!("held"),
    }
}

fn track(revision: u64, title: &str) -> Snapshot {
    let bytes = CefMediaSnapshot {
        properties: crate::CefMediaProperties {
            title: title.into(),
            ..Default::default()
        },
        ..Default::default()
    }
    .encode(revision)
    .unwrap();
    Snapshot::decode(&bytes, revision).unwrap()
}

#[test]
fn a_track_waits_for_the_words_of_the_page_to_stop_and_only_where_it_is_listened_to() {
    let stopped = WordsStopped::told(true);
    let mut document = Listeners::default();
    document.register(Kind::Status, "status");
    document.accept(track(1, "Song"), None).unwrap();
    assert!(document.next(Kind::Properties, 1).is_none(), "no listener");
    let (_, due) = document.next(Kind::Status, 1).unwrap();
    assert!(matches!(due, Due::Part(_, Contents::Common)));

    assert!(matches!(
        document.register(Kind::Properties, "track"),
        Some(Due::Held)
    ));
    // Another track comes before the words are stopped.
    document.accept(track(2, "Other"), None).unwrap();
    let (_, due) = document.next(Kind::Properties, 2).unwrap();
    assert!(matches!(due, Due::Held));
    // The same snapshot again, now that they are.
    let changed = document.accept(track(2, "Other"), stopped).unwrap();
    assert_eq!(changed, [false, true, false, false, false]);
    let (_, due) = document.next(Kind::Properties, 2).unwrap();
    assert!(matches!(due, Due::Part(_, Contents::Personal(_))));
    assert!(document.next(Kind::Properties, 2).is_none(), "given once");
    assert!(document.accept(track(2, "Other"), stopped).is_none());
    // From now on a track is given at once.
    assert!(matches!(
        document.register(Kind::Properties, "late"),
        Some(Due::Part(..))
    ));
}

#[test]
fn a_page_without_a_track_waits_for_nothing() {
    let mut document = Listeners::default();
    document.accept(track(1, ""), None).unwrap();
    for kind in Kind::ALL {
        let due = document.register(kind, ()).unwrap();
        assert!(matches!(due, Due::Part(_, Contents::Common)));
    }
}

#[test]
fn a_listener_that_waits_gets_the_latest_snapshot_again() {
    let mut browser = Browser::default();
    let document = (1, 10, 1);
    browser.accept(encoded(7, CefMediaPlayback::Playing));
    let (ticket, _) = browser.next(document).unwrap();
    browser.acknowledge(ticket);
    assert!(browser.next(document).is_none());
    browser.listens(Ticket {
        context: 9,
        ..ticket
    });
    assert!(browser.next(document).is_none(), "another document");
    browser.listens(Ticket {
        revision: 1,
        ..ticket
    });
    assert_eq!(browser.next(document).unwrap().0, ticket);
}

#[test]
fn browser_coalesces_revisions_and_replays_the_latest_to_each_document() {
    let mut browser = Browser::default();
    let first_doc = (1, 10, 1);
    let second_doc = (2, 10, 2);
    browser.accept(encoded(1, CefMediaPlayback::Playing));
    let (first, _) = browser.next(first_doc).unwrap();

    browser.accept(encoded(2, CefMediaPlayback::Paused));
    browser.accept(encoded(3, CefMediaPlayback::Stopped));
    browser.accept(encoded(2, CefMediaPlayback::Playing));
    assert!(browser.next(first_doc).is_none());
    browser.acknowledge(first);
    let (old_page, latest) = browser.next(first_doc).unwrap();
    assert_eq!(latest.revision, 3);
    let (new_page, replay) = browser.next(second_doc).unwrap();
    assert_eq!(new_page.context, second_doc.0);
    assert_eq!(replay.bytes, latest.bytes);

    browser.acknowledge(old_page);
    browser.accept(encoded(4, CefMediaPlayback::Playing));
    assert!(browser.next(second_doc).is_none());
    browser.acknowledge(new_page);
    assert_eq!(browser.next(second_doc).unwrap().1.revision, 4);
}

#[test]
fn document_release_drops_callbacks_and_a_new_document_gets_full_state() {
    let mut current = Some(Listeners::default());
    let callback = Rc::new(12);
    let old_callback = Rc::downgrade(&callback);
    assert!(
        current
            .as_mut()
            .unwrap()
            .register(Kind::Status, callback)
            .is_none()
    );
    let delivered = current
        .as_mut()
        .unwrap()
        .accept(snapshot(1, CefMediaPlayback::Playing), None);
    assert_eq!(delivered, Some([true; 5]));
    assert!(current.as_mut().unwrap().next(Kind::Status, 1).is_some());

    // Context release removes this renderer document before later IPC can resolve it.
    drop(current.take());
    assert!(old_callback.upgrade().is_none());
    assert!(
        current
            .as_mut()
            .and_then(|listeners| listeners.next(Kind::Status, 2))
            .is_none()
    );

    let mut new_document = Listeners::default();
    for (index, kind) in Kind::ALL.into_iter().enumerate() {
        assert!(new_document.register(kind, index).is_none());
    }
    assert_eq!(
        new_document.accept(snapshot(1, CefMediaPlayback::Playing), None),
        Some([true; 5])
    );
    for (index, kind) in Kind::ALL.into_iter().enumerate() {
        let (callback, due) = new_document.next(kind, 1).unwrap();
        assert_eq!(*callback, index);
        assert!(given(due).part(kind).is_object());
    }
}

#[test]
fn replacement_registration_delivers_immediately_and_subsequent_changes_use_it() {
    use serde_json::json;
    let mut document = Listeners::default();
    assert!(document.register(Kind::Playback, "old").is_none());
    assert_eq!(
        document.accept(snapshot(1, CefMediaPlayback::Stopped), None),
        Some([true; 5])
    );
    let now = given(document.register(Kind::Playback, "new").unwrap());
    assert_eq!(now.part(Kind::Playback), &json!({"state":0}));
    assert!(
        document.next(Kind::Playback, 1).is_none(),
        "immediate registration satisfied the pending callback"
    );
    assert_eq!(
        document.accept(snapshot(2, CefMediaPlayback::Paused), None),
        Some([false, false, false, true, false])
    );
    let (listener, latest) = document.next(Kind::Playback, 2).unwrap();
    assert_eq!(*listener, "new");
    let latest = given(latest);
    assert_eq!(latest.part(Kind::Playback), &json!({"state":2}));
    assert_eq!(
        document.accept(snapshot(1, CefMediaPlayback::Playing), None),
        None
    );
    assert_eq!(
        document.accept(snapshot(3, CefMediaPlayback::Paused), None),
        Some([false; 5])
    );
}
