//! Screensaver lock source: the pure state of the watched names fed with
//! wire-format messages as the bus delivers them, without a bus. [The
//! names, paths and signal shapes are from the screensavers' source, not
//! captured from a live session.]
use super::*;
use wlr_platform::dbus::{
    Header, METHOD_RETURN, Message, SIGNAL, Writer, message_from, parse, strings,
};

const CINNAMON: usize = 0;
const XFCE: usize = 2;
const FREEDESKTOP: usize = 3;
const ERROR: u8 = 3;

fn signal(sender: &str, path: &str, interface: &str, member: &str, body: (&str, &[u8])) -> Message {
    parse(&message_from(
        &Header {
            kind: SIGNAL,
            serial: 7,
            path,
            interface,
            member,
            destination: None,
            reply_serial: None,
        },
        sender,
        body.0,
        body.1,
    ))
    .unwrap()
}

fn boolean(value: u32) -> Vec<u8> {
    let mut body = Writer::default();
    body.u32(value);
    body.bytes
}

fn active_changed(sender: &str, service: usize, active: bool) -> Message {
    let Service {
        path, interface, ..
    } = SERVICES[service];
    signal(
        sender,
        path,
        interface,
        ACTIVE_CHANGED,
        ("b", &boolean(u32::from(active))),
    )
}

fn owner_changed(sender: &str, name: &str, old: &str, new: &str) -> Message {
    let (signature, body) = strings(&[name, old, new]);
    signal(
        sender,
        BUS_PATH,
        BUS,
        "NameOwnerChanged",
        (&signature, &body),
    )
}

fn reply(kind: u8, signature: &str, body: &[u8]) -> Message {
    let mut bytes = message_from(
        &Header {
            kind: METHOD_RETURN,
            serial: 9,
            path: "/",
            interface: "x.Reply",
            member: "Reply",
            destination: None,
            reply_serial: Some(1),
        },
        ":1.5",
        signature,
        body,
    );
    bytes[1] = kind;
    parse(&bytes).unwrap()
}

/// A watch where `name` is owned by `owner` and has answered `active`.
fn answered(index: usize, owner: &str, active: bool) -> Watch {
    let mut watch = Watch::default();
    watch.owner(index, Some(owner));
    watch.answered(
        index,
        owner,
        &reply(METHOD_RETURN, "b", &boolean(u32::from(active))),
    );
    watch
}

#[test]
fn screensaver_lock_starts_unknown_and_asks_each_new_owner() {
    let mut watch = Watch::default();
    assert_eq!((watch.active(), watch.state()), (None, "no-screensaver"));
    assert_eq!(watch.unread(), None);
    watch.handle(&owner_changed(BUS, "org.cinnamon.ScreenSaver", "", ":1.40"));
    assert_eq!(watch.unread(), Some((CINNAMON, ":1.40".into())));
    watch.answered(CINNAMON, ":1.40", &reply(METHOD_RETURN, "b", &boolean(0)));
    assert_eq!(watch.unread(), None);
    assert_eq!(
        (watch.active(), watch.state()),
        (Some(false), "screensaver")
    );
    watch.handle(&active_changed(":1.40", CINNAMON, true));
    assert_eq!(watch.active(), Some(true));
    // The screensaver quits: its last word no longer counts.
    watch.handle(&owner_changed(BUS, "org.cinnamon.ScreenSaver", ":1.40", ""));
    assert_eq!((watch.active(), watch.state()), (None, "no-screensaver"));
    assert_eq!(watch.unread(), None);
}

#[test]
fn screensaver_lock_trusts_only_the_owner_of_the_name() {
    let cases: &[(&str, Message, Option<bool>)] = &[
        (
            "the owner",
            active_changed(":1.40", CINNAMON, true),
            Some(true),
        ),
        (
            "another client on the owner's path",
            active_changed(":1.66", CINNAMON, true),
            Some(false),
        ),
        (
            "the owner of another name's path",
            active_changed(":1.40", XFCE, true),
            Some(false),
        ),
        (
            "a forged owner change not from the bus daemon",
            owner_changed(":1.66", "org.cinnamon.ScreenSaver", ":1.40", ":1.66"),
            Some(false),
        ),
        (
            "another member",
            signal(
                ":1.40",
                SERVICES[CINNAMON].path,
                SERVICES[CINNAMON].interface,
                "WakeUpScreen",
                ("b", &boolean(1)),
            ),
            Some(false),
        ),
        (
            "a malformed body",
            signal(
                ":1.40",
                SERVICES[CINNAMON].path,
                SERVICES[CINNAMON].interface,
                ACTIVE_CHANGED,
                ("u", &boolean(1)),
            ),
            Some(false),
        ),
        (
            "a boolean out of range",
            signal(
                ":1.40",
                SERVICES[CINNAMON].path,
                SERVICES[CINNAMON].interface,
                ACTIVE_CHANGED,
                ("b", &boolean(2)),
            ),
            Some(false),
        ),
        (
            "an owner change of an unwatched name",
            owner_changed(BUS, "org.example.Other", "", ":1.66"),
            Some(false),
        ),
    ];
    for (name, message, expected) in cases {
        let mut watch = answered(CINNAMON, ":1.40", false);
        watch.handle(message);
        assert_eq!(watch.active(), *expected, "{name}");
    }
}

#[test]
fn screensaver_lock_skips_an_owner_without_get_active() {
    // A power manager's inhibit-only org.freedesktop.ScreenSaver.
    let mut watch = Watch::default();
    watch.owner(FREEDESKTOP, Some(":1.9"));
    watch.answered(FREEDESKTOP, ":1.9", &reply(ERROR, "", &[]));
    assert_eq!((watch.unread(), watch.active()), (None, None));
    // A reply that is not one boolean counts the same.
    watch.owner(FREEDESKTOP, Some(":1.10"));
    watch.answered(FREEDESKTOP, ":1.10", &reply(METHOD_RETURN, "s", &[]));
    assert_eq!((watch.unread(), watch.active()), (None, None));
    // A real screensaver taking the name over is asked again.
    watch.owner(FREEDESKTOP, Some(":1.11"));
    assert_eq!(watch.unread(), Some((FREEDESKTOP, ":1.11".into())));
}

#[test]
fn screensaver_lock_drops_an_answer_from_a_former_owner() {
    let mut watch = Watch::default();
    watch.owner(XFCE, Some(":1.20"));
    // The name changes hands while :1.20's GetActive is pending.
    watch.owner(XFCE, Some(":1.21"));
    watch.answered(XFCE, ":1.20", &reply(METHOD_RETURN, "b", &boolean(1)));
    assert_eq!(watch.active(), None);
    assert_eq!(watch.unread(), Some((XFCE, ":1.21".into())));
    // The same owner again changes nothing (no re-read, value kept).
    watch.answered(XFCE, ":1.21", &reply(METHOD_RETURN, "b", &boolean(0)));
    watch.owner(XFCE, Some(":1.21"));
    assert_eq!((watch.unread(), watch.active()), (None, Some(false)));
}

#[test]
fn screensaver_lock_is_locked_when_any_name_is_active() {
    // xfce4-screensaver owns its own name and the freedesktop one.
    let mut watch = answered(XFCE, ":1.30", false);
    watch.owner(FREEDESKTOP, Some(":1.30"));
    watch.answered(
        FREEDESKTOP,
        ":1.30",
        &reply(METHOD_RETURN, "b", &boolean(0)),
    );
    assert_eq!(watch.active(), Some(false));
    watch.handle(&active_changed(":1.30", FREEDESKTOP, true));
    assert_eq!(watch.active(), Some(true));
    watch.handle(&active_changed(":1.30", FREEDESKTOP, false));
    watch.handle(&active_changed(":1.30", XFCE, true));
    assert_eq!(watch.active(), Some(true));
}

#[test]
fn screensaver_lock_match_rules_name_the_sender() {
    let [owner, active] = rules(&SERVICES[CINNAMON]);
    assert_eq!(
        owner,
        "type='signal',sender='org.freedesktop.DBus',path='/org/freedesktop/DBus',interface='org.freedesktop.DBus',member='NameOwnerChanged',arg0='org.cinnamon.ScreenSaver'"
    );
    assert_eq!(
        active,
        "type='signal',sender='org.cinnamon.ScreenSaver',path='/org/cinnamon/ScreenSaver',interface='org.cinnamon.ScreenSaver',member='ActiveChanged'"
    );
}
