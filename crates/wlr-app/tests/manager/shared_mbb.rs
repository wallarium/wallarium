//! Make-before-break of a Shared group (decision `shared/group-make-before-break`): a candidate generation
//! prepares next to the running one, which retires only after the
//! candidate's first frames. CPU fixture: synthetic roots on the real wire,
//! no native present.
//!
//! The candidate lifecycle (chunk 2): activation held until every member is
//! prepared, the running members stopped only after every candidate member
//! presented, the commit after the running generation is gone, refusal and
//! `activation-timeout` before activation. The scope of two generations
//! (chunk 1), the path choice (chunk 3) and the sound handoff (chunk 4) are
//! not exercised here: the fixture holds both generations itself.
use super::*;
use crate::manager_runtime::group_runtime::transitions::Intent;
use crate::manager_runtime::group_runtime::{
    CANDIDATE_PREPARE_DEADLINE, CandidatePhase, GroupSwitch,
};
use wlr_control::protocol::RejectedCode;

/// The running generation of `desk` on A and B and a candidate generation
/// of another wallpaper next to it, still preparing.
pub(super) struct MbbFixture {
    pub(super) runtime: RuntimeFixture,
    /// Test end of the running root's control channel, kept open like a
    /// live one.
    pub(super) running_peer: UnixStream,
    /// Request of the running generation.
    pub(super) running: u64,
    /// Request of the candidate generation.
    pub(super) candidate: u64,
}

/// Deliver the source-ready fact and the first two events of a bound member.
pub(super) fn prepare_candidate_member(
    server: &mut Server,
    candidate: &mut GroupWorker,
    index: usize,
) -> Result<()> {
    candidate.profile = true;
    let address = candidate.members[index].expected.address.clone();
    let binding = binding(index as u64 + 11);
    server.group_member_event(
        candidate,
        Message::Member {
            address: address.clone(),
            event: MemberEvent::VisualState {
                binding,
                sequence: 1,
            },
        },
    )?;
    let physical = binding.size.physical;
    let ticket = address.ticket;
    server.group_member_event(
        candidate,
        Message::Member {
            address,
            event: MemberEvent::Prepared {
                binding,
                sequence: 1,
                receipt: RenderReceipt {
                    ticket,
                    width: physical.width,
                    height: physical.height,
                    rgba_bytes: physical.width as usize * physical.height as usize * 4,
                },
            },
        },
    )
}

/// A candidate generation of `specification` next to the running one
/// `replaces`, as `start_group_candidate` launches it: its own member
/// tickets beside the running members' (`State::begin_candidate`).
fn candidate_group(
    fixture: &mut RuntimeFixture,
    specification: &GroupSpecification,
    owner: &Assignment,
    replaces: u64,
    scopes: &std::path::Path,
) -> GroupWorker {
    let ticket = fixture.base.server.state.reserve_group_root().unwrap();
    let generation = GroupGeneration::new(ticket.request).unwrap();
    let members = specification
        .members
        .iter()
        .map(|assignment| {
            let ticket = fixture
                .base
                .server
                .state
                .begin_candidate(assignment.clone(), Instant::now())
                .unwrap();
            GroupMember {
                expected: ExpectedMember {
                    address: MemberAddress {
                        group: generation,
                        output: assignment.output.clone(),
                        ticket,
                    },
                    assignment: assignment.clone(),
                    current: None,
                    current_lane: None,
                    sent: None,
                    withdrawal: None,
                },
                stage: MemberStage::Waiting,
                committed: false,
                stop_requested: false,
                stop_nonce: None,
                historical_presents: 0,
                actual_confirmed: false,
                visual_receipt: None,
                contexts: std::collections::VecDeque::new(),
                deadline: None,
                activation: None,
                applied_interval: None,
                frame_stats: None,
                doubt: None,
            }
        })
        .collect();
    let (mut worker, peer) = fixture.base.cpu_worker(RESTART_KEY);
    fixture.peer = peer;
    worker.ticket = ticket;
    worker.stage = Stage::Preparing;
    // Its own held scope next to the running generation's (decision
    // `shared/group-candidate-generation-scope`).
    fixture
        .base
        .server
        .recovery
        .test_launch_group_candidate(owner, ticket, scopes)
        .expect("candidate scope next to the running generation");
    GroupWorker {
        specification: specification.clone(),
        owner: owner.clone(),
        worker,
        members,
        profile: false,
        clock: None,
        endpoint: "synthetic".into(),
        audio_started: false,
        audio_permitted: false,
        source_clean: None,
        stopping: false,
        stop_command_pending: false,
        successor_deadline: None,
        error: None,
        crashed: false,
        dirty: false,
        terminal: TerminalObservations::default(),
        candidate_phase: Some(CandidatePhase::Preparing {
            deadline: Instant::now() + CANDIDATE_PREPARE_DEADLINE,
        }),
        replaces: Some(replaces),
        fit: None,
    }
}

fn running_desk(runtime: &mut RuntimeFixture) -> (UnixStream, u64) {
    let scopes = runtime.base.root.join("scopes");
    std::fs::create_dir(&scopes).unwrap();
    let first = runtime.group.as_ref().unwrap();
    let specification = first.specification.clone();
    let owner = first.owner.clone();
    let first_request = first.worker.ticket.request;
    // The fixture's first generation never ran: release its tickets and
    // its held generation.
    for member in &specification.members {
        runtime.base.server.state.cancel(&member.output);
    }
    runtime
        .base
        .server
        .recovery
        .test_forget_generation(first_request);
    // Keep the running members' pending tickets beside the candidate's.
    let running = synthetic_restarted_group(runtime, &specification, &owner);
    let running_request = running.worker.ticket.request;
    let running_peer = std::mem::replace(&mut runtime.peer, UnixStream::pair().unwrap().0);
    // Both generations hold removable stand-in scopes in one delegated
    // root, so their retirement is proven as in the service.
    let recovery = &mut runtime.base.server.recovery;
    recovery.test_capability(&scopes);
    recovery.test_hold_removable_generation(RESTART_KEY, running.worker.ticket, &scopes);
    runtime.base.server.groups.insert("desk".into(), running);
    (running_peer, running_request)
}

impl MbbFixture {
    pub(super) fn new() -> Self {
        let mut runtime = restart_fixture();
        let (running_peer, running_request) = running_desk(&mut runtime);
        let scopes = runtime.base.root.join("scopes");
        let running = &runtime.base.server.groups["desk"];
        let owner = running.owner.clone();
        let mut next = running.specification.clone();

        // The candidate: the same group with another project.
        let other = runtime.base.scene_assignment("C").project;
        for member in &mut next.members {
            member.project = other.clone();
        }
        let candidate = candidate_group(&mut runtime, &next, &owner, running_request, &scopes);
        let candidate_request = candidate.worker.ticket.request;
        runtime
            .base
            .server
            .group_candidates
            .insert("desk".into(), candidate);
        Self {
            runtime,
            running_peer,
            running: running_request,
            candidate: candidate_request,
        }
    }

    pub(super) fn server(&mut self) -> &mut Server {
        &mut self.runtime.base.server
    }

    /// Runs `event` against the candidate generation as its root's events
    /// would reach it.
    fn on_candidate(&mut self, event: impl FnOnce(&mut Server, &mut GroupWorker) -> Result<()>) {
        let server = self.server();
        let mut candidate = server.group_candidates.remove("desk").unwrap();
        let result = event(server, &mut candidate);
        server.group_candidates.insert("desk".into(), candidate);
        result.unwrap();
    }

    /// The candidate root prepared its source and member `index` bound and
    /// prepared its first frame.
    pub(super) fn prepare(&mut self, index: usize) {
        self.on_candidate(|server, candidate| prepare_candidate_member(server, candidate, index));
    }

    /// Candidate member `index` presented its frame `confirmation`.
    pub(super) fn present(&mut self, index: usize, confirmation: u64) {
        self.on_candidate(|server, candidate| {
            let member = &candidate.members[index];
            let mut context = member.expected.current.unwrap();
            context.confirmation = confirmation;
            let message = Message::Member {
                address: member.expected.address.clone(),
                event: MemberEvent::FirstPresent(SentFrame {
                    context,
                    lane: LaneSample {
                        lifetime: index as u64 + 11,
                        generation: 1,
                        demand: 0,
                        publication: [1, confirmation + 1],
                    },
                }),
            };
            server.group_member_event(candidate, message)
        });
    }

    fn phase(&self) -> Option<CandidatePhase> {
        self.runtime.base.server.group_candidates["desk"].candidate_phase
    }

    /// The saved intent moves to the candidate's wallpaper and its fallback
    /// is armed, as a choice for the group does.
    pub(super) fn arm(&mut self) -> std::path::PathBuf {
        let previous = self.server().desired_edit();
        let other = self.select_candidate_assignment();
        let server = self.server();
        let enabled = server.enabled.clone();
        server.arm_rejections(&previous, &enabled, &["A", "B"].map(String::from).into());
        assert!(server.rejections.armed("A"));
        assert!(server.rejections.armed("B"));
        other
    }

    fn select_candidate_assignment(&mut self) -> std::path::PathBuf {
        let other = self.runtime.base.server.group_candidates["desk"]
            .specification
            .members[0]
            .project
            .clone();
        let server = self.server();
        let mut next = server.desired_edit();
        for name in ["A", "B"] {
            next.assignments.get_mut(name).unwrap().project = other.clone();
        }
        server.set_desired(&next).unwrap();
        other
    }

    /// The running generation stays as it was: its root, its members and
    /// their tickets.
    fn assert_running_untouched(&mut self) {
        let running = self.running;
        let server = self.server();
        let group = &server.groups["desk"];
        assert_eq!(group.worker.ticket.request, running);
        assert_eq!(group.worker.stage, Stage::Active);
        assert!(!group.stopping && !group.crashed && group.error.is_none());
        for member in &group.members {
            assert_eq!(member.stage, MemberStage::Active);
            assert!(!member.stop_requested);
            let output = &server.state.outputs[&member.expected.address.output];
            assert_eq!(
                output.pending.as_ref().map(|pending| pending.ticket),
                Some(member.expected.address.ticket),
                "the running member keeps its ticket"
            );
            assert!(
                server
                    .launch_stop(&member.expected.address.output)
                    .is_none()
            );
        }
        assert!(received_commands(&mut self.running_peer).is_empty());
    }
}

impl MbbFixture {
    /// One pass of the manager loop's poll: groups, candidates, sound, held
    /// scopes and owed launches.
    pub(super) fn poll(&mut self) {
        self.server().poll().expect("manager poll");
    }

    /// Polls until `done` holds; fails after a few seconds.
    pub(super) fn poll_until(&mut self, what: &str, mut done: impl FnMut(&mut Server) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            self.poll();
            if done(self.server()) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: not reached");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Prepares every candidate member, sends `Activate` and lets every member
    /// present and confirm its first frame: the candidate enters
    /// `RetiringOld` and the running members get `shared-stop-member`.
    pub(super) fn present_all(&mut self) {
        let members = self.server().group_candidates["desk"].members.len();
        for index in 0..members {
            self.prepare(index);
        }
        self.poll();
        assert_eq!(self.phase(), Some(CandidatePhase::Activating));
        for index in 0..members {
            self.present(index, 0);
            self.present(index, 1);
        }
        self.poll();
        assert_eq!(self.phase(), Some(CandidatePhase::RetiringOld));
    }

    /// The running root after `shared-stop-member`, as the real one: each
    /// member withdrawn (the CPU fixture never bound them, so an unbound
    /// cancellation), then the stop, its source and cleanup receipts and its
    /// exit; its scope is proven empty and removed by the manager.
    pub(super) fn retire_running(&mut self) {
        let running = self.running;
        self.withdraw_running();
        self.poll_until("the running generation retired", |server| {
            server
                .groups
                .get("desk")
                .is_none_or(|group| group.worker.ticket.request != running)
        });
    }

    /// [`Self::retire_running`] up to the root's receipts, without waiting
    /// for the generation to leave.
    pub(super) fn withdraw_running(&mut self) {
        let running = self.running;
        let members: Vec<_> = self.server().groups["desk"]
            .members
            .iter()
            .map(|member| member.expected.address.clone())
            .collect();
        for address in members {
            send(
                &mut self.running_peer,
                &json!({"event":"shared-member-unbound-cancelled","request":running,
                    "output":address.output,"member_request":address.ticket.request,
                    "member_connection":address.ticket.connection}),
            )
            .unwrap();
        }
        self.poll_until("the running root stopped", |server| {
            server
                .groups
                .get("desk")
                .is_none_or(|group| group.worker.ticket.request != running || group.stopping)
        });
        send(
            &mut self.running_peer,
            &json!({"event":"shared-source-retired","request":running,"clean":true}),
        )
        .unwrap();
        send(
            &mut self.running_peer,
            &json!({"event":"retired","request":running,"clean":true,"ok":true,"error":null}),
        )
        .unwrap();
    }
}

// не запускался
#[test]
fn an_unplugged_unchanged_member_does_not_hold_the_next_generation() {
    use crate::manager::Connection;
    use crate::manager_runtime::group_runtime::output_owners::{GroupSlot, Owner};
    use crate::manager_runtime::group_runtime::transitions::seam;

    let mut runtime = restart_fixture();
    let server = &mut runtime.base.server;
    let mut initial = server.desired_edit();
    let mut c = initial.assignments["A"].clone();
    c.output = "C".into();
    // Extend the fixture's internal process before simulating the unplug.
    initial.groups[0].members.push(c.output.clone());
    initial.assignments.insert(c.output.clone(), c.clone());
    server.set_desired(&initial).unwrap();
    server.enabled.insert(c.output.clone());
    runtime
        .group
        .as_mut()
        .unwrap()
        .specification
        .members
        .push(c);
    let (mut running_peer, running) = running_desk(&mut runtime);
    let scopes = runtime.base.root.join("scopes");
    let (worker, peer) = runtime.base.cpu_worker(RESTART_KEY);
    runtime.peer = peer;
    seam::hand_in_group_root(worker, scopes);

    let server = &mut runtime.base.server;
    for output in ["A", "B", "C"] {
        server.state.outputs.get_mut(output).unwrap().connection = Connection::Present;
    }
    super::topology_detach::bind(server, "A");
    let a = server.groups["desk"].members[0].expected.address.ticket;
    send(
        &mut running_peer,
        &json!({"event":"shared-member-unbound","request":running,
            "output":"A","member_request":a.request,"member_connection":a.connection}),
    )
    .unwrap();
    server.poll_groups().unwrap();
    assert_eq!(server.state.outputs["A"].connection, Connection::Absent);
    assert_eq!(server.groups["desk"].members[0].stage, MemberStage::Waiting);
    assert!(server.groups["desk"].members[0].deadline.is_none());
    server.output_owners_invariant().unwrap();

    let previous = server.desired_edit();
    let mut assignments = previous.assignments.clone();
    assignments.get_mut("B").unwrap().fps += 1;
    let next = server.planned(&assignments, &server.enabled);
    let planned = next.group_of("A").expect("A keeps its Shared process");
    assert_eq!(planned.id, "desk");
    assert_eq!(planned.members, ["A", "B", "C"]);
    server.set_desired(&next).unwrap();
    server
        .reconcile(
            &previous,
            &Intent {
                touched: ["B".to_owned()].into(),
                again: BTreeSet::new(),
                start: true,
                asked: crate::manager_runtime::attempt::Asked::Edit,
                chosen: BTreeSet::new(),
            },
            &mut BTreeMap::new(),
        )
        .unwrap();
    let candidate = server
        .group_candidates
        .get("desk")
        .expect("B's FPS change starts a candidate while A is unplugged");
    let root = candidate.worker.ticket.request;
    let a_next = candidate.members[0].expected.address.ticket;
    assert_ne!(a, a_next);
    server.output_owners_invariant().unwrap();
    assert!(matches!(server.owners("A").preparing,
        Some(Owner::Member { slot: GroupSlot::Candidate, address, .. }) if address.ticket == a_next));

    let mut fixture = MbbFixture {
        runtime,
        running_peer,
        running,
        candidate: root,
    };
    for index in [1, 2] {
        fixture.prepare(index);
    }
    fixture.poll();
    assert_eq!(fixture.phase(), Some(CandidatePhase::Activating));
    for index in [1, 2] {
        fixture.present(index, 0);
        fixture.present(index, 1);
    }
    fixture.poll();
    assert_eq!(fixture.phase(), Some(CandidatePhase::RetiringOld));
    fixture.retire_running();
    fixture.poll_until("B is showing at its new FPS", |server| {
        server.output_owners_invariant().unwrap();
        server.groups.get("desk").is_some_and(|group| {
            group.worker.ticket.request == root && group.members[1].stage == MemberStage::Active
        })
    });
    let server = fixture.server();
    assert_eq!(
        server.state.outputs["B"].confirmed.as_ref(),
        next.assignments.get("B")
    );
    assert_eq!(server.state.outputs["A"].connection, Connection::Absent);
    assert_eq!(server.groups["desk"].members[0].stage, MemberStage::Waiting);
}

/// Contract stubs: every candidate fits, so a switch of a running group is
/// make-before-break (chunk 3), and no candidate starts yet.
#[test]
fn contract_stubs_fit_and_switch_make_before_break() {
    let mut fixture = MbbFixture::new();
    let server = fixture.server();
    assert_eq!(server.group_switch("desk"), GroupSwitch::MakeBeforeBreak);
    // A candidate lives already: no second one.
    assert!(!server.start_group_candidate("desk").unwrap());
}

/// The group's scope does not admit a second generation yet (chunk 1): the
/// start falls back to break-before-make and leaves no candidate ticket.
#[test]
fn a_refused_candidate_launch_leaves_no_candidate_tickets() {
    let mut fixture = MbbFixture::new();
    let server = fixture.server();
    let candidate = server.group_candidates.remove("desk").unwrap();
    for member in &candidate.members {
        let address = &member.expected.address;
        assert!(
            server
                .state
                .cancel_candidate(&address.output, address.ticket)
                .is_some()
        );
    }
    server.quarantine.push(candidate.worker);
    assert!(!server.start_group_candidate("desk").unwrap());
    assert!(server.group_candidates.is_empty());
    assert!(
        server
            .state
            .outputs
            .values()
            .all(|output| output.candidate.is_none())
    );
    fixture.assert_running_untouched();
}

/// A candidate next to the running generation: both are polled; status
/// still shows the running generation.
#[test]
fn a_candidate_next_to_the_running_generation_is_held_apart() {
    let mut fixture = MbbFixture::new();
    let (running, candidate) = (fixture.running, fixture.candidate);
    assert_ne!(running, candidate);
    let server = fixture.server();
    server.poll_groups().expect("both generations poll");
    assert_eq!(server.groups["desk"].worker.ticket.request, running);
    assert_eq!(server.groups["desk"].worker.stage, Stage::Active);
    assert_eq!(
        server.group_candidates["desk"].worker.ticket.request,
        candidate
    );
    assert!(matches!(
        server.group_candidates["desk"].candidate_phase,
        Some(CandidatePhase::Preparing { .. })
    ));
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    for member in members_of(&status) {
        assert_eq!(member.generation, Some(running), "{}", member.name);
    }
}

/// The candidate starts next to the running generation: `Activate` waits
/// for every candidate member's `Prepared`, the running generation stays
/// Active until every candidate member presented, then its members get
/// `shared-stop-member`; once it is gone the candidate is the group's
/// generation and commits.
#[test]
fn the_running_generation_stays_until_every_candidate_member_presented() {
    let mut fixture = MbbFixture::new();
    let candidate = fixture.candidate;
    let other = fixture.arm();
    // The accepted candidate owes both events before its first frame settles the fallbacks.
    fixture
        .server()
        .owe_transactions(&["A", "B"].map(String::from).into());

    fixture.prepare(0);
    fixture.server().poll_groups().unwrap();
    assert!(matches!(
        fixture.phase(),
        Some(CandidatePhase::Preparing { .. })
    ));
    assert!(
        received_commands(&mut fixture.runtime.peer).is_empty(),
        "Activate is held while a member still prepares"
    );
    fixture.assert_running_untouched();

    fixture.prepare(1);
    fixture.server().poll_groups().unwrap();
    assert_eq!(fixture.phase(), Some(CandidatePhase::Activating));
    assert_eq!(
        received_commands(&mut fixture.runtime.peer),
        ["shared-member", "shared-member"],
        "Activate to every candidate member at once"
    );
    fixture.assert_running_untouched();

    // First frames: member A presents and confirms, B not yet.
    fixture.present(0, 0);
    fixture.present(0, 1);
    fixture.server().poll_groups().unwrap();
    assert_eq!(fixture.phase(), Some(CandidatePhase::Activating));
    fixture.assert_running_untouched();

    fixture.present(1, 0);
    fixture.present(1, 1);
    fixture.server().poll_groups().unwrap();
    assert_eq!(fixture.phase(), Some(CandidatePhase::RetiringOld));
    let stops: Vec<Value> = (0..2)
        .map(|_| receive(&mut fixture.running_peer, 4096).unwrap())
        .collect();
    assert_eq!(
        stops
            .iter()
            .map(|stop| (
                stop["command"].as_str().unwrap(),
                stop["output"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [("shared-stop-member", "A"), ("shared-stop-member", "B")]
    );
    let server = fixture.server();
    assert!(
        server.groups["desk"]
            .members
            .iter()
            .all(|member| member.stop_requested && member.stage == MemberStage::Detaching)
    );
    assert!(
        server.state.outputs["A"].candidate.is_some(),
        "the candidate commits after the running generation is gone"
    );

    // The running root retires as the real one does; its scope is proven
    // and removed, then the candidate commits.
    fixture.retire_running();
    fixture.poll_until("the candidate committed", |server| {
        server.group_candidates.is_empty()
    });
    fixture.poll();
    let server = fixture.server();
    let group = &server.groups["desk"];
    assert_eq!(group.worker.ticket.request, candidate);
    assert_eq!(group.candidate_phase, None);
    assert_eq!(group.worker.stage, Stage::Active);
    assert!(group.audio_permitted);
    for member in &group.members {
        assert_eq!(member.stage, MemberStage::Active);
        assert!(member.committed);
        let output = &server.state.outputs[&member.expected.address.output];
        assert!(output.pending.is_none() && output.candidate.is_none());
        assert_eq!(output.confirmed.as_ref().unwrap().project, other);
        assert!(output.running);
    }
    assert!(!server.rejections.armed("A"));
    assert!(!server.rejections.armed("B"));
}

/// A candidate member fails before `Activate`: the candidate retires, the
/// running generation is untouched and the assignment is rejected
/// (`activation-failed`), not a crash of the group.
#[test]
fn a_candidate_refused_before_activate_keeps_the_running_generation() {
    use wlr_control::protocol::{Event, TransactionPhase};
    let mut fixture = MbbFixture::new();
    let candidate = fixture.candidate;
    let previous = fixture.server().groups["desk"].specification.members[0]
        .project
        .clone();
    let other = fixture.arm();
    let server = fixture.server();
    server.persist(None, true).unwrap();
    server.owe_transactions(&["A", "B"].map(String::from).into());
    fixture.prepare(0);
    let address = fixture.server().group_candidates["desk"].members[1]
        .expected
        .address
        .clone();
    let message = Message::Member {
        address,
        event: MemberEvent::MemberFailed("scene failed to load".into()),
    };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    send(
        &mut fixture.runtime.peer,
        &json!({"event":"shared-member","request":candidate,"message":message}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !fixture.server().group_candidates["desk"].stopping {
        assert!(Instant::now() < deadline, "candidate failure not observed");
        fixture
            .server()
            .poll_groups()
            .expect("a refused candidate is not a manager-wide error");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        received_commands(&mut fixture.runtime.peer).contains(&"stop".to_owned()),
        "the candidate root is stopped"
    );
    fixture.assert_running_untouched();
    let server = fixture.server();
    assert!(server.last_error.is_none(), "{:?}", server.last_error);
    assert!(server.launches().is_empty(), "no relaunch: nothing stopped");
    assert!(
        server
            .state
            .outputs
            .values()
            .all(|output| output.candidate.is_none() && output.last_failure.is_none())
    );
    assert!(server.desired.values().all(|a| a.project == previous));
    let wire = server.wire_status(&mut super::super::control::WireCache::default());
    for member in members_of(&wire) {
        let rejected = member.last_rejected.as_ref().expect("last_rejected");
        assert_eq!(rejected.code, RejectedCode::ActivationFailed);
        assert_eq!(rejected.project, other.display().to_string());
        assert!(rejected.message.contains("scene failed to load"));
    }
    let failed: Vec<_> = server
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::Transaction {
                    phase: TransactionPhase::Failed,
                    ..
                }
            )
        })
        .cloned()
        .collect();
    assert_eq!(event_outputs(&failed), ["A", "B"], "{failed:?}");
}

/// The candidate does not prepare within `CANDIDATE_PREPARE_DEADLINE`: it is
/// refused with `activation-timeout` and the running generation stays.
#[test]
fn a_candidate_past_its_deadline_is_refused_as_activation_timeout() {
    let mut fixture = MbbFixture::new();
    let previous = fixture.server().groups["desk"].specification.members[0]
        .project
        .clone();
    fixture.arm();
    fixture.prepare(0);
    fixture
        .server()
        .group_candidates
        .get_mut("desk")
        .unwrap()
        .candidate_phase = Some(CandidatePhase::Preparing {
        deadline: Instant::now() - Duration::from_secs(1),
    });
    fixture.server().poll_groups().unwrap();
    assert!(fixture.server().group_candidates["desk"].stopping);
    fixture.assert_running_untouched();
    let server = fixture.server();
    assert!(server.desired.values().all(|a| a.project == previous));
    let wire = server.wire_status(&mut super::super::control::WireCache::default());
    for member in members_of(&wire) {
        let rejected = member.last_rejected.as_ref().expect("last_rejected");
        assert_eq!(rejected.code, RejectedCode::ActivationTimeout);
    }
}

/// The gate runs out with one member confirmed: the refusal names the member that never
/// showed, not the first one of the group.
#[test]
fn a_refused_activation_names_the_member_that_never_showed() {
    let mut fixture = MbbFixture::new();
    fixture.arm();
    fixture.prepare(0);
    fixture.prepare(1);
    fixture.server().poll_groups().unwrap();
    fixture.present(0, 0);
    fixture.present(0, 1);
    let candidate = fixture.server().group_candidates.get_mut("desk").unwrap();
    for member in &mut candidate.members {
        member.deadline = Some(Instant::now());
    }
    fixture.server().poll_groups().unwrap();
    assert!(fixture.server().group_candidates["desk"].stopping);
    let wire = fixture
        .server()
        .wire_status(&mut super::super::control::WireCache::default());
    for member in members_of(&wire) {
        let rejected = member.last_rejected.as_ref().expect("last_rejected");
        assert!(
            rejected
                .message
                .starts_with("candidate member B presentation gate timed out: no picture"),
            "{}",
            rejected.message
        );
    }
}

/// `status.outputs[].process` comes from the runtime topology (decision
/// `shared/auto-topology`): two outputs of one running Shared process name
/// each other as peers and carry the same opaque id; the internal group key
/// is not an address. A monitor of the process that went away has none.
#[test]
fn outputs_of_one_shared_process_name_each_other_as_peers() {
    use wlr_control::protocol::{OutputInfo, ProcessKind};
    let monitor = |name: &str| -> OutputInfo {
        serde_json::from_value(serde_json::json!({
            "name": name, "scale": 1.0, "transform": "normal"
        }))
        .unwrap()
    };
    let mut fixture = MbbFixture::new();
    let server = fixture.server();
    // The live watch reports both monitors connected.
    server
        .seen_outputs
        .observe(&[monitor("A"), monitor("B")], true);
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    let process = |name: &str| {
        status
            .outputs
            .iter()
            .find(|o| o.name == name)
            .and_then(|o| o.process.clone())
            .unwrap_or_else(|| panic!("{name} has a process"))
    };
    let (a, b) = (process("A"), process("B"));
    assert_eq!(a.kind, ProcessKind::Shared);
    assert_eq!(b.kind, ProcessKind::Shared);
    assert_eq!(a.peers, ["B"]);
    assert_eq!(b.peers, ["A"]);
    assert_eq!(a.id, b.id, "one process, one id");
    assert_eq!(a.reason, None, "a shared process has no separate reason");

    // B's monitor goes away (the live watch reports only A).
    server.seen_outputs.observe(&[monitor("A")], true);
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    let b = status.outputs.iter().find(|o| o.name == "B").unwrap();
    assert!(!b.connected);
    assert_eq!(b.process, None, "a disconnected output has no process");
}

/// Report K7 (a): without a live output source, an `Active` Shared member
/// whose surface is not bound yet is still on a connected monitor: its
/// output keeps its process (and the restart record there). Only a member
/// that waits for its monitor makes the output disconnected.
#[test]
fn an_active_member_without_a_bound_surface_stays_connected() {
    use wlr_control::protocol::{ProcessKind, Stage as WireStage};
    let mut fixture = restart_fixture();
    let mut group = fixture.group.take().unwrap();
    for member in &mut group.members {
        member.stage = MemberStage::Active;
        member.expected.current = None;
    }
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), group);
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    for name in ["A", "B"] {
        let output = status.outputs.iter().find(|o| o.name == name).unwrap();
        assert_eq!(output.stage, WireStage::WaitingForOutput, "{name}");
        assert!(
            output.connected,
            "{name}: the binding is not the connection"
        );
        let process = output.process.as_ref().expect("its process shows");
        assert_eq!(process.kind, ProcessKind::Shared);
    }
    server.groups.get_mut("desk").unwrap().members[1].stage = MemberStage::Waiting;
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    let b = status.outputs.iter().find(|o| o.name == "B").unwrap();
    assert!(!b.connected, "a waiting member's monitor is away");
}

/// Report K7 (b): the fault of a Shared process that failed before its
/// first frame shows on each of its outputs with the action, as the former
/// `groups[].error` did: `recovery` names `manager recover` and the cause.
#[test]
fn a_shared_failure_before_the_first_frame_names_the_action_on_each_output() {
    let mut fixture = restart_fixture();
    let mut group = fixture.group.take().unwrap();
    group.worker.stage = Stage::Preparing;
    let server = &mut fixture.base.server;
    let reason = "assignment 0 (output \"A\"): unknown config field \"properties\"";
    server.fail_group(&mut group, reason.into(), None).unwrap();
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    for name in ["A", "B"] {
        let output = status.outputs.iter().find(|o| o.name == name).unwrap();
        let recovery = output.recovery.as_ref().expect("the fault shows");
        // The cause is a code (decision `protocol/status-error-codes`);
        // the text stays for the log.
        assert_eq!(
            recovery.code,
            wlr_control::protocol::ProblemCode::RestartBlocked,
            "{name}: {recovery:?}"
        );
        let message = recovery.message.as_deref().unwrap();
        assert!(message.contains("manager recover"), "{name}: {message}");
        assert!(
            message.contains("unknown config field"),
            "{name}: {message}"
        );
    }
}

/// Report K7 (b): a running Shared process that lost its sound keeps the
/// picture; each of its outputs shows the warning in `last_failure`, as
/// the former `groups[].error` did.
#[test]
fn a_silenced_shared_process_warns_on_each_output() {
    let mut fixture = restart_fixture();
    let group = fixture.group.take().unwrap();
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), group);
    let owner = server.groups["desk"].owner.output.clone();
    server
        .fail_group_audio(&owner, "audio timeout: opening playback stream")
        .unwrap();
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    for name in ["A", "B"] {
        let output = status.outputs.iter().find(|o| o.name == name).unwrap();
        let warning = output.last_failure.as_ref().expect("the warning shows");
        assert_eq!(
            warning.code,
            wlr_control::protocol::ProblemCode::AudioDisabledAfterFailures,
            "{name}: {warning:?}"
        );
        let message = warning.message.as_deref().unwrap();
        assert!(
            message.contains("opening playback stream"),
            "{name}: {message}"
        );
    }
}

#[path = "shared_mbb_status.rs"]
mod status;

#[path = "shared_mbb_flow.rs"]
mod flow;

/// The `transaction` events queued for subscribers.
fn transaction_events(server: &Server) -> Vec<wlr_control::protocol::Event> {
    server
        .events
        .iter()
        .filter(|event| matches!(event, wlr_control::protocol::Event::Transaction { .. }))
        .cloned()
        .collect()
}

/// Decision `protocol/transaction-terminal-event`: a candidate of a change
/// that armed no rollback (a new topology, a `start`) refused
/// before activation still ends its change in one `transaction` `failed`
/// with the code.
#[test]
fn a_candidate_refused_without_a_rollback_ends_its_change_failed() {
    use wlr_control::protocol::{Event, TransactionPhase};
    let mut fixture = MbbFixture::new();
    fixture.select_candidate_assignment();
    fixture.prepare(0);
    let server = fixture.server();
    assert!(!server.rejections.armed("A"));
    assert!(!server.rejections.armed("B"));
    server.owe_transactions(&["A", "B"].map(String::from).into());
    let accepted = server.revision;
    server.events = Default::default();
    server
        .group_candidates
        .get_mut("desk")
        .unwrap()
        .candidate_phase = Some(CandidatePhase::Preparing {
        deadline: Instant::now() - Duration::from_secs(1),
    });
    server.poll_groups().unwrap();
    assert!(server.group_candidates["desk"].stopping);
    let events = transaction_events(server);
    assert_eq!(event_outputs(&events), ["A", "B"], "{events:?}");
    assert!(
        events.iter().all(|event| matches!(
            event,
            Event::Transaction {
                phase: TransactionPhase::Failed,
                revision,
                code: Some(RejectedCode::ActivationTimeout),
                applied: None,
                ..
            } if *revision == accepted
        )),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(server.rejections.owed("B"), None);
}

/// Decision `protocol/transaction-terminal-event`: a refused candidate whose
/// rollback cannot be saved still ends its change in `transaction` `failed`
/// before the error goes up.
#[test]
fn a_refused_candidate_whose_rollback_is_not_saved_ends_its_change_failed() {
    use wlr_control::protocol::{Event, TransactionPhase};
    let mut fixture = MbbFixture::new();
    fixture.arm();
    fixture.prepare(0);
    let server = fixture.server();
    server.owe_transactions(&["A", "B"].map(String::from).into());
    server.events = Default::default();
    server.uncertain = true;
    server
        .group_candidates
        .get_mut("desk")
        .unwrap()
        .candidate_phase = Some(CandidatePhase::Preparing {
        deadline: Instant::now() - Duration::from_secs(1),
    });
    let _ = server.poll_groups();
    let events = transaction_events(server);
    assert_eq!(event_outputs(&events), ["A", "B"], "{events:?}");
    assert!(
        events.iter().all(|event| matches!(
            event,
            Event::Transaction {
                phase: TransactionPhase::Failed,
                code: Some(RejectedCode::ActivationTimeout),
                ..
            }
        )),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed("A"), None);
    assert_eq!(server.rejections.owed("B"), None);
}

#[path = "topology_refusals_mbb.rs"]
mod refusals;
