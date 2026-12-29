//! Synthetic wire samples exercise matching, never native-present provenance.
use super::*;
use crate::config::Config;

fn member(output: &str, request: u64, fps: u32) -> ExpectedMember {
    let mut member = unbound(output, request, fps);
    let binding = visual::binding(&json!({"connection":1,"surface":1,"geometry":1,"physical":[8,4],"logical":[8,4],"scale120":120})).unwrap();
    let current = SentFrame {
        context: FrameContext {
            binding,
            sequence: 0,
            confirmation: 0,
        },
        lane: LaneSample {
            lifetime: 1,
            generation: 1,
            demand: 0,
            publication: [1, 1],
        },
    };
    member.current = Some(current.context);
    member.current_lane = Some(current.lane);
    member.sent = Some(current);
    member.withdrawal = Some(VisualWithdrawalRequest {
        sequence: 7,
        expected: binding,
    });
    member
}
fn unbound(output: &str, request: u64, fps: u32) -> ExpectedMember {
    let assignment = Config::parse(&serde_json::to_vec(&json!({"version":11,"assignments":[{"output":output,"project":"/fixture/scene","fps":fps}]})).unwrap()).unwrap().assignments.pop().unwrap();
    ExpectedMember {
        address: MemberAddress {
            group: GroupGeneration::new(90).unwrap(),
            output: output.to_owned(),
            ticket: Ticket {
                request,
                connection: 0,
            },
        },
        assignment,
        current: None,
        current_lane: None,
        sent: None,
        withdrawal: None,
    }
}

#[test]
fn shared_control_unbound_initial_member_needs_no_fabricated_native_identity() {
    let mut members = [unbound("A", 1, 60), member("B", 2, 30)];
    let sibling = members[1].clone();
    {
        let group = ExpectedGroup::new(members[0].address.group, &members).unwrap();
        let initial = &members[0];
        for (event, matched) in [
            (
                MemberEvent::Attach(Box::new(initial.assignment.clone())),
                Matched::Attach,
            ),
            (
                MemberEvent::MemberFailed("output not available".to_owned()),
                Matched::MemberFailed,
            ),
        ] {
            let dto = message(initial, event);
            assert_eq!(
                group
                    .validate(&Message::parse(&dto.encode().unwrap()).unwrap())
                    .unwrap(),
                matched
            );
        }
        assert_eq!(
            group
                .validate(&Message::StopGroup(initial.address.group))
                .unwrap(),
            Matched::StopGroup
        );
        let binding = sibling.current.unwrap().binding;
        let request = sibling.withdrawal.unwrap();
        for event in [
            MemberEvent::Activate {
                sequence: 0,
                confirmation: 0,
            },
            MemberEvent::Confirm {
                sequence: 0,
                confirmation: 0,
            },
            MemberEvent::VisualState {
                binding,
                sequence: 0,
            },
            MemberEvent::Prepared {
                binding,
                sequence: 0,
                receipt: RenderReceipt {
                    ticket: initial.address.ticket,
                    width: 8,
                    height: 4,
                    rgba_bytes: 128,
                },
            },
            MemberEvent::FirstPresent(sibling.sent.unwrap()),
            MemberEvent::Detach(request),
            MemberEvent::Detached(VisualWithdrawalReceipt {
                request,
                binding: request.expected,
            }),
        ] {
            assert!(
                group.validate(&message(initial, event)).is_err(),
                "unbound frame-dependent event must refuse"
            );
        }
        assert_eq!(
            group
                .validate(&message(
                    &sibling,
                    MemberEvent::FirstPresent(sibling.sent.unwrap())
                ))
                .unwrap(),
            Matched::Present {
                current_identity: true
            }
        );
    }
    // Binding can become known before there is any lane/Publication sample.
    members[0].current = sibling.current;
    {
        let group = ExpectedGroup::new(members[0].address.group, &members).unwrap();
        assert_eq!(
            group
                .validate(&message(&members[0], prepared(&members[0])))
                .unwrap(),
            Matched::Prepared
        );
        assert!(members[0].current_lane.is_none());
    }
    // A retained historical sent frame can outlive the current binding.
    members[0].sent = member("A", 1, 60).sent;
    members[0].current = None;
    let group = ExpectedGroup::new(members[0].address.group, &members).unwrap();
    assert_eq!(
        group
            .validate(&message(
                &members[0],
                MemberEvent::FirstPresent(members[0].sent.unwrap())
            ))
            .unwrap(),
        Matched::Present {
            current_identity: false
        }
    );
    assert_eq!(
        members[1], sibling,
        "waiting/retired neighbor must not alter active sibling"
    );
}
fn message(member: &ExpectedMember, event: MemberEvent) -> Message {
    Message::Member {
        address: member.address.clone(),
        event,
    }
}
fn wire(message: &Message) -> Value {
    serde_json::from_slice(&message.encode().unwrap()).unwrap()
}
fn parse(value: &Value) -> Result<Message> {
    Message::parse(&serde_json::to_vec(value).unwrap())
}
fn prepared(member: &ExpectedMember) -> MemberEvent {
    MemberEvent::Prepared {
        binding: member.current.unwrap().binding,
        sequence: member.current.unwrap().sequence,
        receipt: RenderReceipt {
            ticket: member.address.ticket,
            width: 8,
            height: 4,
            rgba_bytes: 128,
        },
    }
}

#[test]
fn shared_control_two_members_keep_distinct_tickets_and_local_fps() {
    let members = [member("A", 1, 60), member("B", 2, 30)];
    let group = ExpectedGroup::new(members[0].address.group, &members).unwrap();
    for member in &members {
        let attach = message(
            member,
            MemberEvent::Attach(Box::new(member.assignment.clone())),
        );
        assert_eq!(group.validate(&attach).unwrap(), Matched::Attach);
        assert_eq!(Message::parse(&attach.encode().unwrap()).unwrap(), attach);
    }
    let wrong = message(
        &members[1],
        MemberEvent::Attach(Box::new(members[0].assignment.clone())),
    );
    assert!(group.validate(&wrong).is_err());
    assert_eq!(
        group
            .validate(&Message::StopGroup(members[0].address.group))
            .unwrap(),
        Matched::StopGroup
    );
    assert!(
        group
            .validate(&Message::StopGroup(GroupGeneration::new(1).unwrap()))
            .is_err(),
        "member request must not address group stop"
    );
}

#[test]
fn shared_control_member_mapping_bounds_duplicates_and_survivor() {
    let members = (0..5)
        .map(|index| member(&format!("O{index}"), index + 1, 60))
        .collect::<Vec<_>>();
    let generation = members[0].address.group;
    assert!(ExpectedGroup::new(generation, &[]).is_err());
    assert!(ExpectedGroup::new(generation, &members[..1]).is_ok());
    assert!(ExpectedGroup::new(generation, &members[..4]).is_ok());
    assert!(ExpectedGroup::new(generation, &members).is_err());
    let mut pair = members[..2].to_vec();
    pair[1].address.ticket = pair[0].address.ticket;
    assert!(ExpectedGroup::new(generation, &pair).is_err());
    pair[1] = pair[0].clone();
    assert!(ExpectedGroup::new(generation, &pair).is_err());
    pair[1] = members[1].clone();
    pair[1].address.group = GroupGeneration::new(91).unwrap();
    assert!(ExpectedGroup::new(generation, &pair).is_err());
    pair[1] = members[1].clone();
    pair[1].assignment.output = "other".to_owned();
    assert!(ExpectedGroup::new(generation, &pair).is_err());
}

#[test]
fn shared_control_all_member_variants_roundtrip_without_admission_effects() {
    let members = [member("A", 1, 60)];
    let member = &members[0];
    let group = ExpectedGroup::new(member.address.group, &members).unwrap();
    let request = member.withdrawal.unwrap();
    let events = [
        (
            MemberEvent::Attach(Box::new(member.assignment.clone())),
            Matched::Attach,
        ),
        (
            MemberEvent::Activate {
                sequence: 0,
                confirmation: 0,
            },
            Matched::Activate,
        ),
        (
            MemberEvent::Confirm {
                sequence: 0,
                confirmation: 0,
            },
            Matched::Confirm,
        ),
        (MemberEvent::Detach(request), Matched::Detach),
        (
            MemberEvent::VisualState {
                binding: member.current.unwrap().binding,
                sequence: 0,
            },
            Matched::VisualState,
        ),
        (prepared(member), Matched::Prepared),
        (
            MemberEvent::FirstPresent(member.sent.unwrap()),
            Matched::Present {
                current_identity: true,
            },
        ),
        (
            MemberEvent::Detached(VisualWithdrawalReceipt {
                request,
                binding: request.expected,
            }),
            Matched::DetachedVisualOnly,
        ),
        (
            MemberEvent::MemberFailed("surface unavailable".to_owned()),
            Matched::MemberFailed,
        ),
        (
            MemberEvent::FrameInterval {
                interval_ns: 13_888_792,
            },
            Matched::FrameInterval,
        ),
        (
            MemberEvent::FrameStats(wlr_platform::FrameStats {
                fps_tenths: 600,
                discarded_tenths: Some(0),
                source: wlr_platform::FrameSource::Presentation,
            }),
            Matched::FrameStats,
        ),
        (
            MemberEvent::DesktopStacking(crate::manager::desktop_stacking_status(COVERED)),
            Matched::DesktopStacking,
        ),
        (MemberEvent::Reached(PresentStep::Drawn), Matched::Reached),
    ];
    for (event, matched) in events {
        let original = message(member, event);
        let decoded = Message::parse(&original.encode().unwrap()).unwrap();
        assert_eq!(decoded, original);
        assert_eq!(group.validate(&decoded).unwrap(), matched);
    }
}

#[test]
fn shared_control_stale_address_sequence_and_confirmation_refused() {
    let members = [member("A", 1, 60), member("B", 2, 30)];
    let group = ExpectedGroup::new(members[0].address.group, &members).unwrap();
    for field in ["group", "output", "request", "connection"] {
        let mut bad = message(
            &members[0],
            MemberEvent::Activate {
                sequence: 0,
                confirmation: 0,
            },
        );
        let Message::Member { address, .. } = &mut bad else {
            unreachable!()
        };
        match field {
            "group" => address.group = GroupGeneration::new(91).unwrap(),
            "output" => address.output = "B".to_owned(),
            "request" => address.ticket.request = 2,
            "connection" => address.ticket.connection = 1,
            _ => unreachable!(),
        }
        assert!(group.validate(&bad).is_err(), "field {field}");
    }
    for event in [
        MemberEvent::Activate {
            sequence: 1,
            confirmation: 0,
        },
        MemberEvent::Activate {
            sequence: 0,
            confirmation: 1,
        },
        MemberEvent::Confirm {
            sequence: 1,
            confirmation: 0,
        },
        MemberEvent::Confirm {
            sequence: 0,
            confirmation: 1,
        },
    ] {
        assert!(group.validate(&message(&members[0], event)).is_err());
    }
    assert_eq!(
        members[1].current.unwrap().sequence,
        0,
        "no sibling state mutation"
    );
}

#[test]
fn shared_control_equal_extent_does_not_merge_visual_generations_or_prepared() {
    let members = [member("A", 1, 60)];
    let member = &members[0];
    let group = ExpectedGroup::new(member.address.group, &members).unwrap();
    for field in ["connection", "surface", "geometry"] {
        let mut changed = member.current.unwrap().binding;
        match field {
            "connection" => changed.connection_generation += 1,
            "surface" => changed.surface_generation += 1,
            "geometry" => changed.geometry_revision += 1,
            _ => unreachable!(),
        };
        assert_eq!(changed.size, member.current.unwrap().binding.size);
        assert!(
            group
                .validate(&message(
                    member,
                    MemberEvent::VisualState {
                        binding: changed,
                        sequence: 0
                    }
                ))
                .is_err()
        );
        let mut event = prepared(member);
        let MemberEvent::Prepared { binding, .. } = &mut event else {
            unreachable!()
        };
        *binding = changed;
        assert!(group.validate(&message(member, event)).is_err());
    }
    for field in ["width", "bytes", "ticket", "sequence"] {
        let mut event = prepared(member);
        let MemberEvent::Prepared {
            receipt, sequence, ..
        } = &mut event
        else {
            unreachable!()
        };
        match field {
            "width" => {
                receipt.width = 4;
                receipt.rgba_bytes = 64;
            }
            "bytes" => receipt.rgba_bytes = 1,
            "ticket" => receipt.ticket.connection = 1,
            "sequence" => *sequence = 1,
            _ => unreachable!(),
        };
        assert!(
            group.validate(&message(member, event)).is_err(),
            "field {field}"
        );
    }
}

#[test]
fn shared_control_historical_present_preserved_but_stale_demand_cannot_ack() {
    let mut members = [member("A", 1, 60)];
    let sent = members[0].sent.unwrap();
    members[0].current_lane.as_mut().unwrap().demand = 1;
    let group = ExpectedGroup::new(members[0].address.group, &members).unwrap();
    assert_eq!(
        group
            .validate(&message(&members[0], MemberEvent::FirstPresent(sent)))
            .unwrap(),
        Matched::Present {
            current_identity: false
        }
    );
    assert!(
        group
            .validate(&message(
                &members[0],
                MemberEvent::FirstPresent(SentFrame {
                    context: members[0].current.unwrap(),
                    lane: members[0].current_lane.unwrap()
                })
            ))
            .is_err(),
        "current state cannot relabel a sent frame"
    );
}

#[test]
fn shared_control_frozen_old_binding_cannot_be_replaced_by_current_binding() {
    let mut members = [member("A", 1, 60)];
    let sent = members[0].sent.unwrap();
    members[0]
        .current
        .as_mut()
        .unwrap()
        .binding
        .geometry_revision = 2;
    members[0].current.as_mut().unwrap().sequence = 1;
    members[0].current.as_mut().unwrap().confirmation = 1;
    members[0].current_lane.as_mut().unwrap().generation = 2;
    members[0].withdrawal = None;
    let group = ExpectedGroup::new(members[0].address.group, &members).unwrap();
    assert_eq!(
        group
            .validate(&message(&members[0], MemberEvent::FirstPresent(sent)))
            .unwrap(),
        Matched::Present {
            current_identity: false
        }
    );
    for field in [
        "binding",
        "sequence",
        "confirmation",
        "lifetime",
        "generation",
        "demand",
        "producer",
        "revision",
    ] {
        let mut bad = sent;
        match field {
            "binding" => bad.context.binding = members[0].current.unwrap().binding,
            "sequence" => bad.context.sequence += 1,
            "confirmation" => bad.context.confirmation += 1,
            "lifetime" => bad.lane.lifetime += 1,
            "generation" => bad.lane.generation += 1,
            "demand" => bad.lane.demand += 1,
            "producer" => bad.lane.publication[0] += 1,
            "revision" => bad.lane.publication[1] += 1,
            _ => unreachable!(),
        };
        assert!(
            group
                .validate(&message(&members[0], MemberEvent::FirstPresent(bad)))
                .is_err(),
            "field {field}"
        );
    }
}

#[test]
fn shared_control_detach_checks_nonce_binding_and_only_classifies_visual() {
    let members = [member("A", 1, 60), member("B", 2, 30)];
    let snapshot = members.clone();
    let group = ExpectedGroup::new(members[0].address.group, &members).unwrap();
    let request = members[0].withdrawal.unwrap();
    for field in ["nonce", "binding", "actual"] {
        let mut receipt = VisualWithdrawalReceipt {
            request,
            binding: request.expected,
        };
        match field {
            "nonce" => receipt.request.sequence += 1,
            "binding" => {
                receipt.request.expected.surface_generation += 1;
                receipt.binding = receipt.request.expected;
            }
            "actual" => receipt.binding.connection_generation += 1,
            _ => unreachable!(),
        };
        assert!(
            group
                .validate(&message(&members[0], MemberEvent::Detached(receipt)))
                .is_err(),
            "field {field}"
        );
    }
    assert_eq!(
        group
            .validate(&message(
                &members[0],
                MemberEvent::Detached(VisualWithdrawalReceipt {
                    request,
                    binding: request.expected
                })
            ))
            .unwrap(),
        Matched::DetachedVisualOnly
    );
    assert_eq!(members, snapshot);
    let survivor = ExpectedGroup::new(members[1].address.group, &members[1..]).unwrap();
    let request = members[1].withdrawal.unwrap();
    assert_eq!(
        survivor
            .validate(&message(
                &members[1],
                MemberEvent::Detached(VisualWithdrawalReceipt {
                    request,
                    binding: request.expected
                })
            ))
            .unwrap(),
        Matched::DetachedVisualOnly,
        "last visual detach cannot certify producer/audio/scope retirement"
    );
}

#[test]
fn shared_control_strict_nested_schema_and_existing_visual_codec() {
    let member = member("A", 1, 60);
    let original = message(&member, MemberEvent::FirstPresent(member.sent.unwrap()));
    let baseline = wire(&original);
    for pointer in [
        "",
        "/member",
        "/member/ticket",
        "/data",
        "/data/binding",
        "/data/lane",
    ] {
        let mut bad = baseline.clone();
        bad.pointer_mut(pointer)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("unknown".to_owned(), json!(true));
        assert!(parse(&bad).is_err(), "pointer {pointer}");
    }
    let request = member.withdrawal.unwrap();
    let mut bad = wire(&message(
        &member,
        MemberEvent::Detached(VisualWithdrawalReceipt {
            request,
            binding: request.expected,
        }),
    ));
    bad["data"]["request"]["unknown"] = json!(1);
    assert!(parse(&bad).is_err());
    assert_eq!(
        baseline["data"]["binding"],
        visual::binding_value(member.current.unwrap().binding)
    );
}

#[test]
fn shared_control_wire_bounds_reject_invalid_numbers_extents_and_text() {
    let member = member("A", 1, 60);
    let baseline = wire(&message(
        &member,
        MemberEvent::FirstPresent(member.sent.unwrap()),
    ));
    for (pointer, value) in [
        ("/member/group", json!(0)),
        ("/member/ticket/request", json!(0)),
        ("/member/ticket/connection", json!(-1)),
        ("/member/output", json!("A B")),
        ("/member/output", json!("a".repeat(256))),
        ("/data/lane/lifetime", json!(0)),
        ("/data/lane/generation", json!(0)),
        ("/data/lane/demand", json!(-1)),
        ("/data/lane/publication", json!([1])),
        ("/data/lane/publication", json!([0, 1])),
        ("/data/lane/publication", json!([1, 0])),
        ("/data/binding/connection", json!(0)),
        ("/data/binding/physical", json!([16385, 4])),
        ("/data/binding/scale120", json!(961)),
        ("/data/sequence", json!(-1)),
    ] {
        let mut bad = baseline.clone();
        *bad.pointer_mut(pointer).unwrap() = value;
        assert!(parse(&bad).is_err(), "pointer {pointer}");
    }
    assert!(Message::parse(&vec![b' '; MAX_BYTES + 1]).is_err());
    for reason in [String::new(), "x".repeat(4097)] {
        assert!(
            message(&member, MemberEvent::MemberFailed(reason))
                .encode()
                .is_err()
        );
    }
    assert!(GroupGeneration::new(0).is_err());
    assert!(parse(&json!({"kind":"ended","member":baseline["member"],"data":{}})).is_err());
    assert!(parse(&json!({"kind":"skipped","member":baseline["member"],"data":{}})).is_err());
}

#[test]
fn shared_control_attach_reuses_existing_parser_and_refuses_changed_recipe() {
    let members = [member("A", 1, 60)];
    let member = &members[0];
    let group = ExpectedGroup::new(member.address.group, &members).unwrap();
    let original = message(
        member,
        MemberEvent::Attach(Box::new(member.assignment.clone())),
    );
    let baseline = wire(&original);
    assert_eq!(baseline["data"], member.assignment.value().unwrap());
    for (field, value) in [("fps", json!(30)), ("project", json!("/fixture/other"))] {
        let mut bad = baseline.clone();
        bad["data"][field] = value;
        assert!(
            parse(&bad).and_then(|dto| group.validate(&dto)).is_err(),
            "field {field}"
        );
    }
    let mut bad = baseline.clone();
    bad["data"]["unknown"] = json!(true);
    assert!(parse(&bad).is_err());
    let mut bad = baseline;
    bad["data"]["fps"] = json!(0);
    assert!(parse(&bad).is_err());
    // Existing initial connection/sequence/confirmation/demand zero survives.
    let initial = message(member, MemberEvent::FirstPresent(member.sent.unwrap()));
    assert_eq!(Message::parse(&initial.encode().unwrap()).unwrap(), initial);
}

#[test]
fn every_step_to_the_first_frame_has_its_own_wire_name() {
    let member = member("A", 1, 60);
    let names = PresentStep::ALL.map(|step| {
        let original = message(&member, MemberEvent::Reached(step));
        let wire = wire(&original);
        assert_eq!(wire["kind"], "reached");
        assert_eq!(parse(&wire).unwrap(), original);
        wire["data"]["step"].as_str().unwrap().to_owned()
    });
    assert_eq!(
        names,
        ["picture", "target", "drawn", "committed", "requested"]
    );
    let mut unknown = wire(&message(&member, MemberEvent::Reached(PresentStep::Drawn)));
    unknown["data"]["step"] = json!("shown");
    assert!(parse(&unknown).is_err());
}

/// Another background keeps covering the wallpaper of one output.
const COVERED: wlr_platform::DesktopStacking = wlr_platform::DesktopStacking {
    manager: None,
    rule: wlr_platform::StackingRule::AboveBackgrounds,
    held: false,
    budget_spent: true,
};

#[test]
fn shared_control_desktop_stacking_has_the_fields_of_the_worker_event() {
    let member = member("A", 1, 60);
    let original = message(
        &member,
        MemberEvent::DesktopStacking(crate::manager::desktop_stacking_status(COVERED)),
    );
    let baseline = wire(&original);
    assert_eq!(baseline["kind"], "desktop-stacking");
    assert_eq!(
        baseline["data"],
        json!({"manager":null,"rule":"above-backgrounds","held":false,
            "warnings":["stacking-not-held"]})
    );
    assert_eq!(parse(&baseline).unwrap(), original);
    let mut extra = baseline;
    extra["data"]["by"] = json!("shell");
    assert!(parse(&extra).is_err(), "strict data fields");
}

/// A member output's measured frame rate travels as its own strict kind
/// `frame-stats`, without a version (decision `protocol/status-frame-stats`).
#[test]
fn shared_control_frame_stats_wire_shape_and_bounds() {
    let member = member("A", 1, 60);
    let original = message(
        &member,
        MemberEvent::FrameStats(wlr_platform::FrameStats {
            fps_tenths: 599,
            discarded_tenths: Some(5),
            source: wlr_platform::FrameSource::Presentation,
        }),
    );
    let baseline = wire(&original);
    assert_eq!(
        baseline,
        json!({"kind":"frame-stats",
            "member":{"group":90,"output":"A","ticket":{"request":1,"connection":0}},
            "data":{"fps_tenths":599,"discarded_tenths":5,"source":"presentation"}})
    );
    assert_eq!(parse(&baseline).unwrap(), original);
    let committed = message(
        &member,
        MemberEvent::FrameStats(wlr_platform::FrameStats {
            fps_tenths: 300,
            discarded_tenths: None,
            source: wlr_platform::FrameSource::Commit,
        }),
    );
    assert_eq!(
        wire(&committed)["data"],
        json!({"fps_tenths":300,"discarded_tenths":null,"source":"commit"})
    );
    for (key, bad) in [
        ("fps_tenths", json!(-1)),
        ("fps_tenths", json!(100_001)),
        ("fps_tenths", json!(59.9)),
        ("discarded_tenths", json!(null)),
        ("source", json!("vrr")),
    ] {
        let mut wire = baseline.clone();
        wire["data"][key] = bad.clone();
        assert!(parse(&wire).is_err(), "{key}: {bad}");
    }
    let mut extra = baseline.clone();
    extra["data"]["late_tenths"] = json!(0);
    assert!(parse(&extra).is_err(), "strict data fields");
    let mut missing = baseline;
    missing["data"]
        .as_object_mut()
        .unwrap()
        .remove("discarded_tenths");
    assert!(parse(&missing).is_err(), "discarded is always written");
}

/// A member's applied presented-frame spacing travels as its own strict kind
/// with the member address of every other member event (decision `groups/frame-interval-protocol-message`).
#[test]
fn shared_control_frame_interval_wire_shape_and_bounds() {
    let member = member("A", 1, 60);
    let original = message(
        &member,
        MemberEvent::FrameInterval {
            interval_ns: 13_888_792,
        },
    );
    let baseline = wire(&original);
    assert_eq!(
        baseline,
        json!({"kind":"frame-interval",
            "member":{"group":90,"output":"A","ticket":{"request":1,"connection":0}},
            "data":{"interval_ns":13_888_792}})
    );
    assert_eq!(parse(&baseline).unwrap(), original);
    for bad in [
        json!(0),
        json!(-1),
        json!(60_000_000_001_u64),
        json!(1.5),
        json!("13888792"),
    ] {
        let mut wire = baseline.clone();
        wire["data"]["interval_ns"] = bad.clone();
        assert!(parse(&wire).is_err(), "{bad}");
    }
    for bound in [1, 60_000_000_000_u64] {
        let mut wire = baseline.clone();
        wire["data"]["interval_ns"] = json!(bound);
        assert!(parse(&wire).is_ok(), "{bound}");
    }
    let mut extra = baseline.clone();
    extra["data"]["applied_hz"] = json!(72.0);
    assert!(parse(&extra).is_err(), "strict data fields");
    let mut missing = baseline.clone();
    missing["data"] = json!({});
    assert!(parse(&missing).is_err(), "interval is required");
    assert!(
        message(&member, MemberEvent::FrameInterval { interval_ns: 0 })
            .encode()
            .is_err(),
        "the encoder re-parses its own output"
    );
    // A kind this build does not know is refused by name, never ignored.
    let mut unknown = baseline;
    unknown["kind"] = json!("frame-rate");
    let error = parse(&unknown).unwrap_err().to_string();
    assert!(error.contains("\"frame-rate\""), "{error}");
}
