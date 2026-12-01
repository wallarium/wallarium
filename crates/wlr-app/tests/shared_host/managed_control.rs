//! Pure synthetic sample tests: no Publication is forged and no native event is
//! claimed to have occurred. The inline adapter only projects a frozen sent frame.
use super::*;
use crate::manager::group_control::{ExpectedGroup, Matched};
use crate::{config::Config, manager::Ticket, manager_visual};
use serde_json::json;

fn member() -> ExpectedMember {
    let assignment = Config::parse(
        &serde_json::to_vec(
            &json!({"version":11,"assignments":[{"output":"A","project":"/fixture/scene"}]}),
        )
        .unwrap(),
    )
    .unwrap()
    .assignments
    .pop()
    .unwrap();
    let binding=manager_visual::binding(&json!({"connection":1,"surface":1,"geometry":1,"physical":[8,4],"logical":[8,4],"scale120":120})).unwrap();
    let sent = SentFrame {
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
    ExpectedMember {
        address: MemberAddress {
            group: crate::manager::group_control::GroupGeneration::new(90).unwrap(),
            output: "A".to_owned(),
            ticket: Ticket {
                request: 1,
                connection: 0,
            },
        },
        assignment,
        current: Some(sent.context),
        current_lane: Some(sent.lane),
        sent: Some(sent),
        withdrawal: None,
    }
}

#[test]
fn shared_control_adapter_synthetic_projection_uses_frozen_not_current_context() {
    let mut members = [member()];
    let sent = members[0].sent.unwrap();
    members[0]
        .current
        .as_mut()
        .unwrap()
        .binding
        .geometry_revision += 1;
    members[0].current.as_mut().unwrap().sequence += 1;
    members[0].current.as_mut().unwrap().confirmation += 1;
    members[0].current_lane.as_mut().unwrap().generation += 1;
    members[0].current_lane.as_mut().unwrap().demand += 1;
    let group = ExpectedGroup::new(members[0].address.group, &members).unwrap();
    let frozen = project(&members[0].address, sent.context, sent.lane);
    assert_eq!(
        group.validate(&frozen).unwrap(),
        Matched::Present {
            current_identity: false
        }
    );
    let relabeled = project(&members[0].address, members[0].current.unwrap(), sent.lane);
    assert!(group.validate(&relabeled).is_err());
    let Message::Member {
        event: MemberEvent::FirstPresent(projected),
        ..
    } = frozen
    else {
        panic!("wrong DTO kind")
    };
    assert_eq!(
        projected, sent,
        "all sent-frame fields, including lane/Publication sample, survive projection"
    );
}

#[test]
fn shared_control_adapter_synthetic_stale_demand_remains_fact_not_latest_ack() {
    let mut members = [member()];
    let sent = members[0].sent.unwrap();
    let projected = project(&members[0].address, sent.context, sent.lane);
    {
        let group = ExpectedGroup::new(members[0].address.group, &members).unwrap();
        assert_eq!(
            group.validate(&projected).unwrap(),
            Matched::Present {
                current_identity: true
            }
        );
    }
    members[0].current_lane.as_mut().unwrap().demand += 1;
    let group = ExpectedGroup::new(members[0].address.group, &members).unwrap();
    assert_eq!(
        group.validate(&projected).unwrap(),
        Matched::Present {
            current_identity: false
        }
    );
    let mut wrong = sent.lane;
    wrong.publication[1] += 1;
    assert!(
        group
            .validate(&project(&members[0].address, sent.context, wrong))
            .is_err()
    );
}

#[test]
fn shared_control_adapter_inline_present_needs_the_frozen_sent_frame() {
    let mut member = member();
    let sent = member.sent.unwrap();
    let message = presented_inline(sent.lane, &member).expect("the frozen sent frame");
    assert_eq!(message, project(&member.address, sent.context, sent.lane));
    let mut other = sent.lane;
    other.demand += 1;
    assert!(
        presented_inline(other, &member).is_err(),
        "a present of another lane sample is not this sent frame"
    );
    member.sent = None;
    assert!(
        presented_inline(sent.lane, &member).is_err(),
        "no frozen context: nothing was sent"
    );
}
