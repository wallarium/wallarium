//! The desired state in edit form with the topology plan's groups (decision
//! `shared/auto-topology`): the runtime form of the plan and what a new
//! intent of an output is. The
//! group commands that edited groups are gone (decision
//! `protocol/v2-without-groups`).
use super::*;

fn assignment(output: &str, project: &str) -> Assignment {
    let document = json!({"version":11,"assignments":[{"output":output,"project":project}]});
    Config::parse(&serde_json::to_vec(&document).unwrap())
        .unwrap()
        .assignments
        .remove(0)
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|name| (*name).to_owned()).collect()
}

/// `outputs` on `/p/old`, with the plan's group `desk` over `members`.
fn planned(outputs: &[&str], members: &[&str]) -> Desired {
    Desired {
        assignments: outputs
            .iter()
            .map(|output| ((*output).to_owned(), assignment(output, "/p/old")))
            .collect(),
        groups: vec![GroupEntry {
            id: "desk".into(),
            members: names(members),
        }],
    }
}

/// The plan's runtime form: Shared with groups, Independent without; both
/// pass the strict validator and come back unchanged.
#[test]
fn the_runtime_form_of_a_plan_round_trips() {
    let mut next = planned(&["A", "B"], &["A", "B"]);
    for member in ["A", "B"] {
        next.assignments.get_mut(member).unwrap().preset = Some("/p/preset".into());
    }
    let RuntimeConfig::Shared(shared) = next.to_runtime().unwrap() else {
        panic!("a plan with a group is Shared");
    };
    let encoded: Value = serde_json::from_slice(&shared.encode().unwrap()).unwrap();
    assert_eq!(encoded["version"], crate::config::CURRENT_VERSION);
    assert!(encoded.get("groups").is_some(), "{encoded}");
    assert_eq!(Desired::from_parts(&BTreeMap::new(), Some(&shared)), next);

    next.groups.clear();
    let RuntimeConfig::Independent(config) = next.to_runtime().unwrap() else {
        panic!("no groups give an independent config");
    };
    let encoded: Value = serde_json::from_slice(&config.encode().unwrap()).unwrap();
    assert_eq!(encoded["version"], crate::config::document_version());
    assert!(encoded.get("groups").is_none());
}

/// Only changing an output's assignment renews its intent (decision
/// `protocol/v2-without-groups`). Joining or leaving a Shared process with
/// the same assignment preserves its current intent.
#[test]
fn renews_only_when_the_output_assignment_changes() {
    let shared = planned(&["A", "B", "C"], &["A", "B"]);
    let mut separate = shared.clone();
    separate.groups.clear();
    for member in ["A", "B"] {
        assert!(!shared.renews(&separate, member), "{member} leaves");
        assert!(!separate.renews(&shared, member), "{member} joins");
    }
    assert!(!shared.renews(&separate, "C"), "C ran separately before");
    let mut changed = shared.clone();
    changed
        .assignments
        .insert("C".into(), assignment("C", "/p/new"));
    assert!(shared.renews(&changed, "C"));
    assert!(!shared.renews(&changed, "A"));

    separate
        .assignments
        .insert("A".into(), assignment("A", "/p/new"));
    assert!(shared.renews(&separate, "A"));
    assert!(!shared.renews(&separate, "B"));
}

/// Live incident 2026-11-20 (decision `groups/member-assignment-schema-v4`):
/// `set-property` commit on a Shared process saved `properties` in the
/// common assignment, and the rebuilt process refused its own attach with
/// `unknown config field "properties"`. The path here is the real one: the
/// edit, the saved desired bytes (no groups, decision
/// `protocol/v2-without-groups`), the restart's parse, the plan's runtime
/// form, the expected members and the attach wire the group process parses.
/// The preset and refresh divisor ride along.
#[test]
fn committed_group_values_survive_the_store_and_the_group_attach_wire() {
    use crate::manager::{
        Ticket,
        group_control::{
            ExpectedGroup, ExpectedMember, GroupGeneration, MemberAddress, MemberEvent, Message,
        },
    };
    let base = planned(&["A", "B"], &["A", "B"]);
    let document = json!({"version":crate::config::CURRENT_VERSION,"assignments":[{
        "output":"A","project":"/p/group","preset":"/p/preset",
        "fps_mode":"refresh-divisor","divisor":2,
        "properties":{"moonlights":{"type":"bool","value":false}}}]});
    let committed = Config::parse(&serde_json::to_vec(&document).unwrap())
        .unwrap()
        .assignments
        .remove(0);
    // Each output's own committed value (transition 3 of decision
    // `shared/auto-topology`): here both members got the same one.
    let mut next = base.clone();
    for member in ["A", "B"] {
        let mut assignment = committed.clone();
        assignment.output = member.to_owned();
        next.assignments.insert(member.to_owned(), assignment);
    }
    // What intent.json keeps as desired and what a restart reads back: the
    // members' assignments without groups; the plan puts them together again.
    let saved = Config {
        assignments: next.assignments.values().cloned().collect(),
    }
    .encode()
    .unwrap();
    let RuntimeConfig::Independent(restored) = RuntimeConfig::parse(&saved).unwrap() else {
        panic!("saved desired has no groups");
    };
    let restarted = Desired {
        assignments: restored
            .assignments
            .into_iter()
            .map(|assignment| (assignment.output.clone(), assignment))
            .collect(),
        groups: next.groups.clone(),
    };
    assert_eq!(restarted, next);
    let RuntimeConfig::Shared(shared) = restarted.to_runtime().unwrap() else {
        panic!("the plan's group is a Shared document");
    };
    let generation = GroupGeneration::new(7).unwrap();
    let members: Vec<ExpectedMember> = shared
        .assignments()
        .iter()
        .enumerate()
        .map(|(index, assignment)| ExpectedMember {
            address: MemberAddress {
                group: generation,
                output: assignment.output.clone(),
                ticket: Ticket {
                    request: index as u64 + 1,
                    connection: 0,
                },
            },
            assignment: assignment.clone(),
            current: None,
            current_lane: None,
            sent: None,
            withdrawal: None,
        })
        .collect();
    assert_eq!(members.len(), 2);
    let group = ExpectedGroup::new(generation, &members).expect("group process accepts members");
    for member in &members {
        assert_eq!(
            member.assignment.properties["moonlights"],
            wlr_content::PropertyValue::Bool(false)
        );
        let message = Message::Member {
            address: member.address.clone(),
            event: MemberEvent::Attach(Box::new(member.assignment.clone())),
        };
        let parsed = Message::parse(&message.encode().unwrap()).expect("attach wire parses");
        assert_eq!(parsed, message);
        group
            .validate(&parsed)
            .expect("attach matches the expected member");
    }
}
