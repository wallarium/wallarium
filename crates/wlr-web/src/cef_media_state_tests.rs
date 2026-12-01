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
        .accept(snapshot(1, CefMediaPlayback::Playing));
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
        new_document.accept(snapshot(1, CefMediaPlayback::Playing)),
        Some([true; 5])
    );
    for (index, kind) in Kind::ALL.into_iter().enumerate() {
        let (callback, state) = new_document.next(kind, 1).unwrap();
        assert_eq!(*callback, index);
        assert!(state.part(kind).is_object());
    }
}

#[test]
fn replacement_registration_delivers_immediately_and_subsequent_changes_use_it() {
    use serde_json::json;
    let mut document = Listeners::default();
    assert!(document.register(Kind::Playback, "old").is_none());
    assert_eq!(
        document.accept(snapshot(1, CefMediaPlayback::Stopped)),
        Some([true; 5])
    );
    let now = document.register(Kind::Playback, "new").unwrap();
    assert_eq!(now.part(Kind::Playback), &json!({"state":0}));
    assert!(
        document.next(Kind::Playback, 1).is_none(),
        "immediate registration satisfied the pending callback"
    );
    assert_eq!(
        document.accept(snapshot(2, CefMediaPlayback::Paused)),
        Some([false, false, false, true, false])
    );
    let (listener, latest) = document.next(Kind::Playback, 2).unwrap();
    assert_eq!(*listener, "new");
    assert_eq!(latest.part(Kind::Playback), &json!({"state":2}));
    assert_eq!(
        document.accept(snapshot(1, CefMediaPlayback::Playing)),
        None
    );
    assert_eq!(
        document.accept(snapshot(3, CefMediaPlayback::Paused)),
        Some([false; 5])
    );
}
