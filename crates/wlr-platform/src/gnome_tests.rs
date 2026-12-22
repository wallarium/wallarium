//! The claim on a fake session bus, and what the extension's source says.
use super::*;
use crate::desktop::fixtures::{Answer, FakeSessionBus, GNOME_FEED, temp_dir, wait_until};
use std::path::PathBuf;

const EXTENSION_JS: &str =
    include_str!("../../../dist/gnome/wallarium@wallarium.github.io/extension.js");
const WINDOWS_JS: &str =
    include_str!("../../../dist/gnome/wallarium@wallarium.github.io/wallpaperWindows.js");
const FEED_JS: &str =
    include_str!("../../../dist/gnome/wallarium@wallarium.github.io/layoutFeed.js");
const METADATA: &str =
    include_str!("../../../dist/gnome/wallarium@wallarium.github.io/metadata.json");

fn bus_path(name: &str) -> PathBuf {
    temp_dir(name).join("bus")
}

/// The fake bus answers `Claim` with `answer`; the result and the arguments.
fn claim(name: &str, answer: Option<Answer>) -> (Result<Claim, GnomeRefusal>, FakeSessionBus) {
    let path = bus_path(name);
    let mut answer = answer;
    let bus = FakeSessionBus::start(
        &path,
        GNOME_FEED,
        true,
        Box::new(move |call| {
            assert_eq!(call.path.as_deref(), Some(PATH));
            assert_eq!(call.interface.as_deref(), Some(INTERFACE));
            assert_eq!(call.member.as_deref(), Some("Claim"));
            assert_eq!(call.strings().unwrap(), ["DP-1"]);
            answer.take()
        }),
    );
    (Claim::request_at(&path, "DP-1"), bus)
}

#[test]
fn a_granted_claim_keeps_its_bus_connection() {
    let (claim, bus) = claim("gnome-claim", Some(Answer::Return("", Vec::new())));
    let claim = claim.unwrap();
    assert!(!bus.closed(), "the extension forgets a caller that left");
    drop(claim);
    wait_until("connection closed", || bus.closed());
}

#[test]
fn a_missing_extension_is_told_apart_from_one_that_refuses() {
    let (missing, _bus) = claim(
        "gnome-missing",
        Some(Answer::Error(
            "org.freedesktop.DBus.Error.ServiceUnknown",
            "The name is not activatable",
        )),
    );
    let error = missing.unwrap_err();
    assert!(matches!(error, GnomeRefusal::ExtensionMissing), "{error}");
    let text = crate::PlatformError::from(error).to_string();
    assert!(
        text.contains("gnome-extensions enable wallarium@wallarium.github.io"),
        "{text}"
    );

    let (refused, _bus) = claim(
        "gnome-refused",
        Some(Answer::Error(
            "org.freedesktop.DBus.Error.UnknownMethod",
            "No such method Claim",
        )),
    );
    let error = refused.unwrap_err();
    assert!(
        matches!(&error, GnomeRefusal::Refused(text) if text == "No such method Claim"),
        "{error}"
    );
}

#[test]
fn the_extension_is_looked_up_before_anything_starts() {
    for owned in [true, false] {
        let path = bus_path(if owned { "gnome-on" } else { "gnome-off" });
        let _bus = FakeSessionBus::start(&path, GNOME_FEED, owned, Box::new(|_| None));
        let found = check_extension(&path);
        assert_eq!(found.is_ok(), owned, "{found:?}");
        if let Err(error) = found {
            assert!(matches!(error, GnomeRefusal::ExtensionMissing), "{error}");
        }
    }
    assert!(matches!(check(false), Err(GnomeRefusal::TooOld)));
}

#[test]
fn an_unreachable_bus_is_an_error() {
    let error = Claim::request_at(&bus_path("gnome-no-bus"), "DP-1").unwrap_err();
    assert!(matches!(error, GnomeRefusal::Bus(_)), "{error}");
}

#[test]
fn the_extension_speaks_the_same_names() {
    let quoted = |text: &str| format!("'{text}'");
    for name in [NAME, PATH, INTERFACE] {
        assert!(EXTENSION_JS.contains(&quoted(name)), "{name}");
    }
    let tag = window_tag("DP-1");
    let prefix = tag.strip_suffix("DP-1").unwrap();
    assert!(WINDOWS_JS.contains(&quoted(prefix)), "{prefix}");
    for name in [GNOME_FEED.path, GNOME_FEED.interface, "Snapshot"] {
        assert!(FEED_JS.contains(&quoted(name)), "{name}");
    }
    let metadata: serde_json::Value = serde_json::from_str(METADATA).unwrap();
    assert_eq!(metadata["uuid"], EXTENSION);
    // GNOME 48 and older have neither the tag nor the window calls used here.
    let versions = metadata["shell-version"].as_array().unwrap();
    assert!(
        versions
            .iter()
            .all(|version| version.as_str().unwrap().parse::<u32>().unwrap() >= 49)
    );
}

#[test]
fn an_old_gnome_is_named_as_the_reason() {
    let text = crate::PlatformError::from(GnomeRefusal::TooOld).to_string();
    assert!(text.contains("GNOME 49 or newer"), "{text}");
}
