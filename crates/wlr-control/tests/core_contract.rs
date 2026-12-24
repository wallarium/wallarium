//! The core, word for word as `docs/user/control-socket.md` promises it to
//! programs outside this repository. A failure here means their programs
//! break: such a change needs a new `CORE_VERSION`, not a new expectation.
//!
//! Every expectation is the whole JSON, so that nothing else slips into what a
//! stranger sees either.

mod common;

use serde_json::{Value, json};
use wlr_control::protocol::{
    Applied, CORE_VERSION, ClientFrame, Contract, ErrorBody, ErrorCode, Event, Offer, OutputStatus,
    ProtocolRange, Reply, Request, ServerFrame, ServerHello, Status, TransactionPhase,
    WallpaperAudio, WallpaperAudioApplied, WallpaperStatus,
    core::{CoreClientFrame, CoreFrame},
};

/// What a program reads of `frame`.
fn told(frame: &ServerFrame) -> Option<Value> {
    CoreFrame::of(frame).map(|frame| serde_json::to_value(frame).unwrap())
}

fn output(value: Value) -> OutputStatus {
    let mut whole = json!({
        "name":"DP-1","connected":true,"stage":"active","enabled":true,
        "make":"Maker","model":"Model","generation":7,"confirmed":null,"desired":null,
        "paused":{"manual":false,"automatic":true},"last_failure":null,"recovery":null
    });
    let whole_map = whole.as_object_mut().unwrap();
    whole_map.extend(value.as_object().unwrap().clone());
    serde_json::from_value(whole).unwrap()
}

/// A state with every promised field, and what a program reads of it.
fn state() -> (Status, Value) {
    let mut status = common::status(12);
    status.diagnostics = Some(json!({"secret":1}));
    status.outputs = vec![
        output(json!({
            "desired":{"output":"DP-1","project":"/w/a","preset":"/w/p","fps":30},
            "paused":{"manual":true,"automatic":false},
            "last_rejected":{"target":{"output":"DP-1"},"project":"/w/b","code":"activation-failed",
                "message":"no such shader","revision":11,"since_ms":5},
            "page":{"restarting":true,"problem":{"code":"script-error","file":"a.js"},
                "network_blocked":["https://a.example"]}
        })),
        output(json!({"name":"DP-2","connected":false,"stage":"waiting-for-output"})),
    ];
    status.wallpapers = vec![
        WallpaperStatus {
            name: None,
            key: "/w/a".into(),
            audio: WallpaperAudio {
                volume: Some(40),
                mute: Some(true),
                sink: Some("speakers".into()),
                ..WallpaperAudio::default()
            },
            sound: None,
        },
        WallpaperStatus {
            name: None,
            key: "/w/b".into(),
            audio: WallpaperAudio::default(),
            sound: None,
        },
    ];
    let told = json!({
        "outputs":[
            {"name":"DP-1","connected":true,"stage":"active","paused":{"manual":true},
             "desired":{"project":"/w/a","preset":"/w/p"}},
            {"name":"DP-2","connected":false,"stage":"off","paused":{"manual":false}}
        ],
        "wallpapers":[
            {"key":"/w/a","audio":{"volume":40,"mute":true}},
            {"key":"/w/b","audio":{"volume":0,"mute":false}}
        ]
    });
    (status, told)
}

#[test]
fn hello_and_accept_are_understood() {
    assert_eq!(CORE_VERSION, 1);
    let hello = json!({"hello":{"core":1,"client":"my-script"}});
    assert!(matches!(
        serde_json::from_value(hello).unwrap(),
        ClientFrame::Hello(hello) if hello.contract == Contract::CORE
    ));
    assert_eq!(
        serde_json::from_value::<ClientFrame>(json!({"id":1,"accept":7})).unwrap(),
        ClientFrame::Accept { id: 1, token: 7 }
    );
}

#[test]
fn every_request_is_understood() {
    let (status, _) = state();
    let understood = |request: Value| {
        let frame = json!({"id":3,"request":request}).to_string();
        CoreClientFrame::parse(frame.as_bytes()).map(|frame| {
            assert_eq!(frame.id, 3);
            serde_json::to_value(frame.request.into_request(&status)).unwrap()
        })
    };
    for (request, meant) in [
        (
            json!({"type":"subscribe"}),
            json!({"type":"subscribe","pictures":false}),
        ),
        (
            json!({"type":"subscribe","pictures":true}),
            json!({"type":"subscribe","pictures":true}),
        ),
        (json!({"type":"pause"}), json!({"type":"pause"})),
        (
            json!({"type":"pause","outputs":["DP-1"]}),
            json!({"type":"pause","outputs":["DP-1"]}),
        ),
        (json!({"type":"resume"}), json!({"type":"resume"})),
        (
            json!({"type":"resume","outputs":["DP-1"]}),
            json!({"type":"resume","outputs":["DP-1"]}),
        ),
        // Only what is named changes; what the core does not show stays.
        (
            json!({"type":"set-wallpaper-audio","wallpaper":"/w/a","audio":{"volume":10}}),
            json!({"type":"set-wallpaper-audio","wallpaper":"/w/a",
                "audio":{"volume":10,"mute":true,"sink":"speakers"},
                "expected_audio":{"volume":40,"mute":true,"sink":"speakers"}}),
        ),
        (
            json!({"type":"set-wallpaper-audio","wallpaper":"/w/a","audio":{"mute":false}}),
            json!({"type":"set-wallpaper-audio","wallpaper":"/w/a",
                "audio":{"volume":40,"mute":false,"sink":"speakers"},
                "expected_audio":{"volume":40,"mute":true,"sink":"speakers"}}),
        ),
    ] {
        let got = understood(request.clone()).unwrap();
        let expected: Request = serde_json::from_value(meant).unwrap();
        assert_eq!(got, serde_json::to_value(expected).unwrap(), "{request}");
    }
    for (request, code) in [
        (json!({"type":"status"}), ErrorCode::NotSupported),
        (json!({"type":"apply"}), ErrorCode::NotSupported),
        (
            json!({"type":"pause","output":"DP-1"}),
            ErrorCode::InvalidRequest,
        ),
        (
            json!({"type":"set-wallpaper-audio","wallpaper":"/w/a","audio":{"sink":"x"}}),
            ErrorCode::InvalidRequest,
        ),
        (json!({}), ErrorCode::InvalidRequest),
    ] {
        assert_eq!(
            understood(request.clone()).unwrap_err().code,
            code,
            "{request}"
        );
    }
}

#[test]
fn every_answer_is_told_whole_and_nothing_more() {
    let hello = ServerFrame::Hello(ServerHello {
        contract: Contract::CORE,
        server: "wallarium/9".into(),
        capabilities: vec!["pictures".parse().unwrap()],
    });
    assert_eq!(
        told(&hello).unwrap(),
        json!({"hello":{"core":1,"server":"wallarium/9","capabilities":["pictures"]}})
    );
    let offer = Offer {
        token: 7,
        meaning: "internal".into(),
    };
    assert_eq!(
        told(&ServerFrame::Offer { id: 1, offer }).unwrap(),
        json!({"id":1,"offer":{"token":7}})
    );
    let mut error = ErrorBody::new(ErrorCode::Conflict, "take the current sound in this error");
    error.audio = Some(Box::default());
    assert_eq!(
        told(&ServerFrame::Error { id: Some(1), error }).unwrap(),
        json!({"id":1,"error":{"code":"conflict",
            "message":"another program changed this meanwhile; try again"}})
    );
    let mut error = ErrorBody::new(ErrorCode::UnsupportedProtocol, "core 9 is not supported");
    error.supported = Some(ProtocolRange { min: 1, max: 1 });
    assert_eq!(
        told(&ServerFrame::Error { id: None, error }).unwrap(),
        json!({"error":{"code":"unsupported-protocol","message":"core 9 is not supported",
            "supported":{"min":1,"max":1}}})
    );
    let (status, state) = state();
    for reply in [
        Reply::Status(status.clone()),
        Reply::WallpaperAudio {
            revision: 12,
            applied: WallpaperAudioApplied::Transaction,
            outputs: vec!["DP-1".into()],
            status,
        },
    ] {
        assert_eq!(
            told(&ServerFrame::Result { id: 1, reply }).unwrap(),
            json!({"id":1,"result":{"status":state}})
        );
    }
}

#[test]
fn every_event_is_told_whole_and_no_other_event() {
    let (status, state) = state();
    let event = |event| told(&ServerFrame::Event(event));
    assert_eq!(
        event(Event::Snapshot {
            seq: 4,
            status: status.clone()
        })
        .unwrap(),
        json!({"event":{"type":"snapshot","status":state}})
    );
    assert_eq!(
        event(Event::StatusChanged { seq: 5, status }).unwrap(),
        json!({"event":{"type":"status-changed","status":state}})
    );
    assert_eq!(
        event(Event::WallpaperShown {
            output: "DP-1".into(),
            project: "/w/a".into(),
            preset: Some("/w/p".into()),
            picture: Some("/c/a.jpg".into()),
            reason: None,
        })
        .unwrap(),
        json!({"event":{"type":"wallpaper-shown","output":"DP-1","project":"/w/a",
            "preset":"/w/p","picture":"/c/a.jpg"}})
    );
    assert_eq!(
        event(Event::WallpaperShown {
            output: "DP-1".into(),
            project: "/w/a".into(),
            preset: None,
            picture: None,
            reason: Some("no memory".into()),
        })
        .unwrap(),
        json!({"event":{"type":"wallpaper-shown","output":"DP-1","project":"/w/a",
            "reason":"no memory"}})
    );
    assert_eq!(
        event(Event::Lagged {}).unwrap(),
        json!({"event":{"type":"lagged"}})
    );
    for other in [
        Event::Transaction {
            output: "DP-1".into(),
            phase: TransactionPhase::Committed,
            revision: 12,
            message: None,
            code: None,
            applied: Some(Applied::Live),
        },
        Event::OutputsChanged {
            outputs: Vec::new(),
        },
        Event::Unknown,
    ] {
        assert_eq!(event(other.clone()), None, "{other:?}");
    }
}

/// Four words for every stage of this release. A monitor with a wallpaper to
/// show is never `off`, not even between two processes: a program that waits
/// for a change would take it for the end.
#[test]
fn stages_are_told_by_what_they_mean() {
    let wallpaper = json!({"output":"DP-1","project":"/w/a","fps":30});
    let told_stage = |fields: Value| {
        let mut status = common::status(1);
        status.outputs = vec![output(fields)];
        let reply = Reply::Status(status);
        let told = told(&ServerFrame::Result { id: 1, reply }).unwrap();
        told["result"]["status"]["outputs"][0]["stage"].clone()
    };
    for (stage, expected) in [
        ("active", "active"),
        ("stopped", "pending"),
        ("retiring", "pending"),
        ("waiting-for-output", "pending"),
        ("preparing-content", "pending"),
        ("preparing", "pending"),
        ("prepared", "pending"),
        ("activating", "pending"),
        ("failed", "pending"),
        ("recovery-required", "failed"),
    ] {
        assert_eq!(
            told_stage(json!({"stage":stage,"desired":wallpaper})),
            expected,
            "{stage}"
        );
        let changing = json!({"stage":stage,"desired":wallpaper,"transition":"reconfiguring"});
        assert_eq!(told_stage(changing), "pending", "{stage}");
        for nothing in [
            json!({"stage":stage}),
            json!({"stage":stage,"desired":wallpaper,"enabled":false}),
            json!({"stage":stage,"desired":wallpaper,"connected":false}),
        ] {
            assert_eq!(told_stage(nothing.clone()), "off", "{nothing}");
        }
    }
}

/// `pending` promises a picture. Without a process it is true between two
/// wallpapers and false once the service has given up.
#[test]
fn a_stopped_output_is_pending_only_while_the_service_still_starts_it() {
    let stage = |restart: Value| {
        let mut status = common::status(12);
        status.outputs = vec![output(json!({
            "stage":"stopped","desired":{"output":"DP-1","project":"/w/a"},
            "process":{"kind":"separate","id":"output:DP-1","peers":[],"restart":restart}
        }))];
        let core = wlr_control::protocol::core::CoreState::from(&status);
        serde_json::to_value(core).unwrap()["outputs"][0]["stage"].clone()
    };
    let restart = |state: &str| json!({"state":state,"project":"/w/a","failures":1,"limit":5,"window_failures":1,"window_limit":10});
    assert_eq!(stage(Value::Null), "pending");
    assert_eq!(stage(restart("restarted")), "pending");
    assert_eq!(stage(restart("blocked")), "failed");
    assert_eq!(stage(restart("exhausted")), "failed");
}
