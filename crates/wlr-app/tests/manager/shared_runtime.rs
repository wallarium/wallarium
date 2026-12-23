//! Owned CPU process + synthetic wire controls. No frame below proves a native present.
use super::*;
use crate::manager::WorkerEvents;
use crate::manager_runtime::tests::{apply_request, outputs, run_accepted};
#[cfg(target_os = "linux")]
use crate::manager_runtime::tests::{
    assert_escalated_stop_within_its_limits, memory_roots, take_stop_phases,
};
use wlr_content::ProjectKind;
use wlr_control::protocol::Request;

#[cfg(target_os = "linux")]
#[test]
fn restore_plans_shared_without_the_blocked_output() {
    use crate::manager_runtime::tests::Fixture;
    use wlr_control::protocol::ProblemCode;

    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let b = Assignment {
        output: "B".into(),
        ..a.clone()
    };
    let c = Assignment {
        output: "C".into(),
        ..a.clone()
    };
    fixture.install(vec![a.clone(), b, c]);
    let server = &mut fixture.server;
    server.enabled = ["A".into(), "B".into(), "C".into()].into();
    server
        .state
        .cleanup_refused("A", ProblemCode::ProcessExited, "explicit recovery needed")
        .unwrap();
    let required = server.state.outputs["A"].recovery_required.clone().unwrap();
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();

    let directory = server.directory.clone();
    let spare = fixture.root.join("spare-restore");
    let placeholder = Server::restore(Store::open(&spare).unwrap(), &spare, false).unwrap();
    drop(std::mem::replace(&mut fixture.server, placeholder));
    fixture.server =
        Server::restore(Store::reopen(&directory).unwrap(), &directory, false).unwrap();
    fixture.server.memory_roots = memory_roots(&fixture.root);
    fixture.server.installation = super::super::install::Installation::fixture(&fixture.root);
    assert!(fixture.server.saved_output_recovery.contains("A"));
    fixture.server.recovery.test_capability(&fixture.root);
    let (worker, mut peer) = fixture.cpu_worker("@shared:auto-1");
    transitions::seam::hand_in_group_root(worker, fixture.root.clone());

    let server = &mut fixture.server;
    server
        .restore_intent(&wlr_platform::StopToken::default())
        .unwrap();
    assert_eq!(server.groups.len(), 1);
    let group = &server.groups["auto-1"];
    let members: Vec<_> = group
        .specification
        .members
        .iter()
        .map(|assignment| assignment.output.as_str())
        .collect();
    assert_eq!(members, ["B", "C"]);
    assert!(server.active.is_empty() && server.candidates.is_empty());
    assert!(!server.launch_owed_for("A"));
    assert!(server.enabled.contains("A"));
    assert_eq!(server.desired["A"], a);
    assert_eq!(
        server.state.outputs["A"].recovery_required.as_ref(),
        Some(&required)
    );
    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["enabled"], json!(["A", "B", "C"]));
    assert_eq!(saved["failures"]["A"]["recovery_required"], json!(required));

    send(
        &mut peer,
        &json!({"event":"retired","request":group.worker.ticket.request,"clean":true,"ok":true}),
    )
    .unwrap();
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
}

struct RuntimeFixture {
    base: super::super::tests::Fixture,
    group: Option<GroupWorker>,
    peer: UnixStream,
}
impl RuntimeFixture {
    fn new() -> Self {
        Self::with_root(false)
    }
    /// `hung`: the group root records SIGTERM but never retires.
    fn with_root(hung: bool) -> Self {
        Self::build(hung, ProjectKind::Scene, None)
    }
    /// A group of one Video wallpaper on A and B (decision `shared/epoch-covers-video`).
    #[cfg(target_os = "linux")]
    fn video() -> Self {
        Self::build(false, ProjectKind::Video, None)
    }
    /// A group of one Web wallpaper on A and B (decision `shared/web-groups`).
    #[cfg(target_os = "linux")]
    fn web() -> Self {
        Self::build(false, ProjectKind::Web, None)
    }
    fn build(hung: bool, kind: ProjectKind, cap: Option<u32>) -> Self {
        Self::build_with_worker(kind, cap, |base, output| {
            if hung {
                base.hung_worker(output)
            } else {
                base.cpu_worker(output)
            }
        })
    }
    fn build_with_worker(
        kind: ProjectKind,
        cap: Option<u32>,
        worker: impl FnOnce(&mut super::super::tests::Fixture, &str) -> (Worker, UnixStream),
    ) -> Self {
        let mut base = super::super::tests::Fixture::new();
        let mut a = if kind == ProjectKind::Video {
            let project = base.root.join("video");
            fs::create_dir(&project).unwrap();
            fs::write(
                project.join("project.json"),
                br#"{"type":"video","file":"clip.mp4"}"#,
            )
            .unwrap();
            fs::write(project.join("clip.mp4"), b"").unwrap();
            Config::parse(
                &serde_json::to_vec(
                    &json!({"version":11,"assignments":[{"output":"A","project":project}]}),
                )
                .unwrap(),
            )
            .unwrap()
            .assignments
            .remove(0)
        } else if kind == ProjectKind::Web {
            base.web_assignment("A")
        } else {
            base.scene_assignment("A")
        };
        let mut b = a.clone();
        b.output = "B".into();
        b.fps = cap.unwrap_or(24);
        a.fps = cap.unwrap_or(a.fps);
        base.install(vec![a.clone(), b.clone()]);
        let specification = GroupSpecification {
            id: "desk".into(),
            members: vec![a, b],
        };
        let (group, peer) = Self::build_group(&mut base, specification, worker);
        Self {
            base,
            group: Some(group),
            peer,
        }
    }
    fn build_group(
        base: &mut super::super::tests::Fixture,
        specification: GroupSpecification,
        worker: impl FnOnce(&mut super::super::tests::Fixture, &str) -> (Worker, UnixStream),
    ) -> (GroupWorker, UnixStream) {
        let root = base.server.state.reserve_group_root().unwrap();
        let generation = GroupGeneration::new(root.request).unwrap();
        let members = specification
            .members
            .iter()
            .map(|assignment| {
                let ticket = base
                    .server
                    .state
                    .begin(assignment.clone(), Instant::now())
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
                    applied_interval: None,
                    frame_stats: None,
                }
            })
            .collect();
        let mut owner = specification.members[0].clone();
        owner.output = format!("@shared:{}", specification.id);
        let (mut worker, peer) = worker(base, &owner.output);
        worker.ticket = root;
        worker.stage = Stage::Prepared;
        let group = GroupWorker {
            specification,
            owner,
            worker,
            members,
            profile: true,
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
            candidate_phase: None,
            replaces: None,
            fit: None,
        };
        (group, peer)
    }
    fn parts(&mut self) -> (&mut Server, &mut GroupWorker) {
        (&mut self.base.server, self.group.as_mut().unwrap())
    }
    fn bind_and_prepare(&mut self, index: usize) {
        let (server, group) = self.parts();
        let address = group.members[index].expected.address.clone();
        let binding = binding(index as u64 + 1);
        server
            .group_member_event(
                group,
                Message::Member {
                    address: address.clone(),
                    event: MemberEvent::VisualState {
                        binding,
                        sequence: 1,
                    },
                },
            )
            .unwrap();
        let physical = binding.size.physical;
        let ticket = group.members[index].expected.address.ticket;
        server
            .group_member_event(
                group,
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
            .unwrap();
    }
    fn advance(&mut self) -> Result<()> {
        let (server, group) = self.parts();
        server.advance_group(group)
    }
    /// A start with a changed desired document while the member's monitor is
    /// gone: the member's transaction carries the new intent, the confirmed
    /// assignment stays the old one (e.g. worker paths after an install).
    fn change_waiting_member(&mut self, index: usize, fps: u32) -> Assignment {
        let (server, group) = self.parts();
        let member = &mut group.members[index];
        assert_eq!(member.stage, MemberStage::Waiting);
        let mut changed = member.expected.assignment.clone();
        changed.fps = fps;
        let name = changed.output.clone();
        server.state.cancel(&name).expect("fixture member pending");
        member.expected.address.ticket =
            server.state.begin(changed.clone(), Instant::now()).unwrap();
        member.expected.assignment = changed.clone();
        server.desired.insert(name, changed.clone());
        changed
    }
    /// Member 0 through the real Prepare/Activate/Confirm/commit exchange.
    fn activate_first(&mut self) {
        self.activate_member(0);
    }

    fn activate_member(&mut self, index: usize) {
        let permit_audio = !self.group.as_ref().unwrap().audio_permitted;
        self.bind_and_prepare(index);
        self.advance().unwrap();
        let activate = receive(&mut self.peer, 4096).unwrap();
        assert_eq!(activate["command"], "shared-member");
        self.present(index, 0).unwrap();
        self.advance().unwrap();
        let _confirm = receive(&mut self.peer, 4096).unwrap();
        self.present(index, 1).unwrap();
        self.advance().unwrap();
        if permit_audio {
            let permit = receive(&mut self.peer, 4096).unwrap();
            assert_eq!(permit["command"], "permit-audio");
        }
        assert_eq!(
            self.group.as_ref().unwrap().members[index].stage,
            MemberStage::Active
        );
    }
    /// The output half of the Shared ExecStop acceptance, with the group owned
    /// by the server as at the live check.
    fn outputs_settled(&mut self) -> bool {
        let group = self.group.take().unwrap();
        self.base.server.groups.insert("desk".into(), group);
        let settled = self.base.server.shared_outputs_quiesce_settled();
        self.group = self.base.server.groups.remove("desk");
        settled
    }
    fn refresh_shared_quiesce(&mut self) -> Result<()> {
        let group = self.group.take().unwrap();
        let server = &mut self.base.server;
        server.groups.insert("desk".into(), group);
        let refreshed = server.refresh_shared_quiesce();
        self.group = Some(
            server
                .groups
                .remove("desk")
                .expect("refresh keeps the group supervised"),
        );
        refreshed
    }
    fn present(&mut self, index: usize, confirmation: u64) -> Result<()> {
        let (server, group) = self.parts();
        let member = &group.members[index];
        let mut context = member.expected.current.unwrap();
        context.confirmation = confirmation;
        let message = Message::Member {
            address: member.expected.address.clone(),
            event: MemberEvent::FirstPresent(SentFrame {
                context,
                lane: LaneSample {
                    lifetime: index as u64 + 1,
                    generation: 1,
                    demand: 0,
                    publication: [1, confirmation + 1],
                },
            }),
        };
        server.group_member_event(group, message)
    }
}
impl Drop for RuntimeFixture {
    fn drop(&mut self) {
        // Existing CPU fixture owns reap/forced cleanup even after a test panic.
        if let Some(group) = self.group.take() {
            self.base.server.quarantine.push(group.worker);
        }
        self.base.server.quarantine.extend(
            std::mem::take(&mut self.base.server.groups)
                .into_values()
                .chain(std::mem::take(&mut self.base.server.group_candidates).into_values())
                .map(|group| group.worker),
        );
    }
}
fn binding(id: u64) -> wlr_platform::VisualBinding {
    crate::manager_visual::binding(&json!({"connection":id,"surface":1,"geometry":1,"physical":[8,4],"logical":[8,4],"scale120":120})).unwrap()
}

#[test]
fn shared_runtime_owned_first_member_commits_without_waiting_for_unbound_sibling() {
    let mut fixture = RuntimeFixture::new();
    let group = fixture.group.as_ref().unwrap();
    let pid = group.worker.owned.id();
    assert!(
        group
            .members
            .iter()
            .all(|member| member.expected.address.ticket.request != group.worker.ticket.request)
    );
    fixture.bind_and_prepare(0);
    fixture.advance().unwrap();
    let activate = receive(&mut fixture.peer, 4096).unwrap();
    assert_eq!(activate["command"], "shared-member");
    assert_eq!(
        fixture.group.as_ref().unwrap().members[1].stage,
        MemberStage::Waiting
    );
    fixture.present(0, 0).unwrap();
    assert!(!fixture.group.as_ref().unwrap().members[0].actual_confirmed);
    fixture.advance().unwrap();
    assert!(
        !fixture.group.as_ref().unwrap().audio_permitted,
        "sending Confirm is not first audio permission"
    );
    let _confirm = receive(&mut fixture.peer, 4096).unwrap();
    fixture.present(0, 1).unwrap();
    fixture.advance().unwrap();
    let permit = receive(&mut fixture.peer, 4096).unwrap();
    assert_eq!(permit["command"], "permit-audio");
    let group = fixture.group.as_ref().unwrap();
    assert_eq!(group.worker.owned.id(), pid);
    assert_eq!(group.members[0].stage, MemberStage::Active);
    assert_eq!(group.members[1].stage, MemberStage::Waiting);
    assert!(fixture.base.server.state.outputs["A"].running);
    assert!(!fixture.base.server.state.outputs["B"].running);
    let saved: Value =
        serde_json::from_slice(&fixture.base.server.store.read().unwrap().unwrap()).unwrap();
    assert!(saved["runtime_active"].as_bool().unwrap());
}

/// Decisions `manager/last-rejected-in-status`, `protocol/v2-without-groups`:
/// the first frame of a Shared member settles that member's owed event.
#[test]
fn shared_runtime_first_frame_sends_committed_for_the_member() {
    use wlr_control::protocol::{Event, TransactionPhase};
    let mut fixture = RuntimeFixture::new();
    let specification = &fixture.group.as_ref().unwrap().specification;
    let first = specification.members[0].output.clone();
    let sibling = &specification.members[1].output;
    let outputs: BTreeSet<_> = [first.clone(), sibling.clone()].into();
    let server = &mut fixture.base.server;
    server.enabled.clone_from(&outputs);
    let accepted = server.revision;
    server.owe_transactions(&outputs);
    fixture.activate_first();
    let server = &fixture.base.server;
    let committed: Vec<_> = server
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::Transaction {
                    phase: TransactionPhase::Committed,
                    ..
                }
            )
        })
        .collect();
    assert!(
        committed.iter().any(|event| matches!(
            event,
            Event::Transaction {
                output,
                revision,
                message: None,
                applied: Some(wlr_control::protocol::Applied::FirstFrame),
                ..
            } if *output == first && *revision == accepted
        )),
        "{committed:?}"
    );
    assert_eq!(
        committed.len(),
        1,
        "one committed for the member that showed its frame: {committed:?}"
    );
    let sibling = &fixture.group.as_ref().unwrap().specification.members[1].output;
    assert_eq!(server.rejections.owed(sibling), Some(accepted));
}

#[cfg(target_os = "linux")]
#[test]
fn member_stop_during_media_discovery_keeps_peer_alive() {
    use crate::shared_host::single::StaticGroupMember;
    use wlr_control::protocol::{Applied, Event, TransactionPhase};

    let limit = Duration::from_secs(5);
    let mut fixture = RuntimeFixture::new();
    let group = fixture.group.as_mut().unwrap();
    group.profile = false;
    group.worker.stage = Stage::Waiting;
    let ticket = group.worker.ticket;
    let config = json!({"version":11,
        "assignments":group.specification.members.iter().map(|member|member.value().unwrap()).collect::<Vec<_>>(),
        "groups":[{"id":"desk","members":["A","B"]}]});
    let members: Vec<_> = group.members.iter().map(|member| {
        let address = &member.expected.address;
        json!({"output":address.output,"request":address.ticket.request,"connection":address.ticket.connection})
    }).collect();
    let (source, snapshot) = media_source::Source::fake_pending(Duration::from_secs(30));
    let server = &mut fixture.base.server;
    server.media = Some(source);
    server
        .send_worker_bootstrap(
            &mut group.worker,
            None,
            json!({
                "config":config,"audio":{},"shared_group":"desk",
                "containment":{"native":{"root_scoped":true,"admitted":null}},
                "members":members
            }),
            None,
        )
        .unwrap();
    let mut input = receive(&mut fixture.peer, WORKER_BOOTSTRAP_BYTES).unwrap();
    let bootstrap = worker_media_bootstrap(&server.directory, &mut input).unwrap();
    assert!(bootstrap.pending_until.is_some());
    server.enabled.insert("B".into());
    let revision = server.revision;
    server.owe_transactions(&[String::from("B")].into());

    let (start, started) = mpsc::channel();
    let (finish, finished) = mpsc::channel::<()>();
    let (spare, _) = UnixStream::pair().unwrap();
    let peer = std::mem::replace(&mut fixture.peer, spare);
    let runner = thread::spawn(move || {
        run_worker_launch(
            peer,
            ticket,
            wlr_platform::StopToken::default(),
            false,
            bootstrap,
            &input,
            |control, launch| {
                let (shared, _) = launch.shared.context("Shared launch expected")?;
                let media = control
                    .media_since(0)
                    .context("initial media snapshot missing")?;
                start.send((control.clone(), shared, media.update.snapshot.playback))?;
                finished.recv_timeout(limit)?;
                Ok(())
            },
        )
    });

    group.stop_member(0, 1).unwrap();
    let status = group
        .send_command(&json!({"command":"status"}))
        .and_then(|()| receive(&mut group.worker.stream, WORKER_COMMAND_BYTES))
        .ok()
        .map(|frame| frame["event"].clone());
    assert_eq!(
        status,
        Some(json!("status")),
        "wire closed after member stop"
    );
    assert!(matches!(started.try_recv(), Err(mpsc::TryRecvError::Empty)));

    *snapshot.lock().unwrap() = Some(media::Received::new(
        media::Update {
            revision: 1,
            thumbnail: None,
            previous_thumbnail_id: None,
            snapshot: media::Snapshot {
                playback: media::Playback::Playing,
                ..Default::default()
            },
        },
        Instant::now(),
    ));
    group.worker.send_media(
        &server.media_snapshot_since(0).unwrap(),
        &Instant::now,
        |stream, frame| crate::manager::write_bounded(stream, frame, Instant::now() + limit),
    );
    let (control, shared, playback) = started.recv_timeout(limit).unwrap();
    assert_eq!(playback, media::Playback::Playing);
    assert!(shared.output_stop(0).is_stopped());
    assert!(!shared.output_stop(1).is_stopped());
    assert!(!control.stop_token().is_stopped());

    let mut handle_event = |group: &mut GroupWorker, expected: &str| {
        let event = receive(&mut group.worker.stream, WORKER_COMMAND_BYTES).unwrap();
        assert_eq!(event["event"], expected);
        server
            .group_event(group, event, WorkerEventBatchPhase::Normal)
            .unwrap();
        server.advance_running_group(group).unwrap();
    };
    control.shared_profile_prepared().unwrap();
    shared.output_returned(0, true).unwrap();
    let mut member = StaticGroupMember::new(&shared, 1, binding(2));
    for event in [
        "shared-profile-prepared",
        "shared-member-unbound-cancelled",
        "shared-member",
        "shared-member",
    ] {
        handle_event(group, event);
    }
    group.send_command(&json!({"command":"status"})).unwrap();
    handle_event(group, "status"); // The wire applied Activate before replying.
    assert_eq!(member.update(1).1.unwrap().context.confirmation, 0);
    handle_event(group, "shared-member");
    group.send_command(&json!({"command":"status"})).unwrap();
    handle_event(group, "status"); // The wire applied Confirm before replying.
    assert!(member.update(1).1.is_none());
    control.shared_presented(1);
    handle_event(group, "shared-member");
    handle_event(group, "audio-permitted");

    assert_eq!(group.members[0].stage, MemberStage::CancelledUnbound);
    let stopped = group.members[0].expected.address.clone();
    for event in [
        MemberEvent::FrameInterval {
            interval_ns: 16_666_667,
        },
        MemberEvent::FrameStats(wlr_platform::FrameStats {
            fps_tenths: 600,
            discarded_tenths: None,
            source: wlr_platform::FrameSource::Presentation,
        }),
    ] {
        server
            .group_member_event(
                group,
                Message::Member {
                    address: stopped.clone(),
                    event,
                },
            )
            .unwrap();
    }
    assert!(group.members[0].applied_interval.is_none());
    assert!(group.members[0].frame_stats.is_none());
    assert_eq!(group.members[1].stage, MemberStage::Active);
    assert!(!server.state.outputs["A"].running);
    assert!(server.state.outputs["B"].running);
    let committed: Vec<_> = server
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::Transaction {
                    phase: TransactionPhase::Committed,
                    ..
                }
            )
        })
        .collect();
    assert!(
        matches!(committed.as_slice(), [Event::Transaction {
        output, revision: applied_revision, applied: Some(Applied::FirstFrame), ..
    }] if output == "B" && *applied_revision == revision),
        "{committed:?}"
    );

    finish.send(()).unwrap();
    runner.join().unwrap().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn shared_static_text_change_before_confirm_commits_each_output_once() {
    use crate::shared_host::single::StaticGroupMember;
    use wlr_control::protocol::{Applied, Event, TransactionPhase};

    let mut fixture = mbb::MbbFixture::new();
    let project = fixture.arm();
    let request = fixture.candidate;
    let server = fixture.server();
    let accepted = server.revision;
    server.owe_transactions(&["A", "B"].map(String::from).into());
    let candidate = &server.group_candidates["desk"];
    assert_eq!(candidate.members.len(), 2);
    let (events, received) = WorkerEvents::channel(32).unwrap();
    let control = Control::new(
        candidate.worker.ticket,
        candidate
            .members
            .iter()
            .map(|member| {
                (
                    member.expected.assignment.clone(),
                    member.expected.address.ticket,
                )
            })
            .collect(),
        events,
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    let mut members: [_; 2] = std::array::from_fn(|index| {
        StaticGroupMember::new(&control, index, binding(index as u64 + 11))
    });
    let forward_events = |peer: &mut UnixStream| {
        for event in received.try_iter() {
            send(peer, &event).unwrap();
        }
    };
    let receive_command = |peer: &mut UnixStream| {
        let command = receive(peer, 4096).unwrap();
        assert_eq!(command["command"], "shared-member");
        Message::parse(&serde_json::to_vec(&command["message"]).unwrap()).unwrap()
    };

    send(
        &mut fixture.runtime.peer,
        &json!({"event":"shared-profile-prepared","request":request}),
    )
    .unwrap();
    forward_events(&mut fixture.runtime.peer);
    fixture.server().poll_group_candidates().unwrap();
    for _ in &members {
        let activate = receive_command(&mut fixture.runtime.peer);
        assert!(matches!(
            activate,
            Message::Member {
                event: MemberEvent::Activate {
                    confirmation: 0,
                    ..
                },
                ..
            }
        ));
        control.command(activate).unwrap();
    }
    let candidate = &fixture.server().group_candidates["desk"];
    assert_eq!(candidate.candidate_phase, Some(CandidatePhase::Activating));
    let deadlines: [_; 2] = std::array::from_fn(|index| {
        candidate.members[index]
            .deadline
            .expect("presentation gate")
    });

    let frame_a = members.each_mut().map(|member| {
        let (_, sent) = member.update(1);
        let sent = sent.expect("frame A presented");
        assert_eq!(sent.context.confirmation, 0);
        sent
    });
    forward_events(&mut fixture.runtime.peer);
    fixture.server().poll_group_candidates().unwrap();
    for (member, first) in fixture.server().group_candidates["desk"]
        .members
        .iter()
        .zip(frame_a)
    {
        assert_eq!(member.stage, MemberStage::Confirming);
        assert_eq!(member.expected.sent, Some(first));
        assert_eq!(member.historical_presents, 1);
        assert!(!member.actual_confirmed && !member.committed);
    }

    // Hold both Confirm commands on the wire through the next text publication.
    let frame_b = members.each_mut().map(|member| {
        let (repaint, sent) = member.update(2);
        assert!(
            !repaint,
            "the changed text schedules B through source demand"
        );
        let sent = sent.expect("frame B presented before Confirm");
        assert_eq!(
            member.update(2),
            (false, None),
            "the static output is idle with B on screen"
        );
        sent
    });
    assert!(
        received.try_recv().is_err(),
        "P5 suppresses projection of B"
    );

    let confirms: [_; 2] = std::array::from_fn(|_| receive_command(&mut fixture.runtime.peer));
    for confirm in &confirms {
        assert!(matches!(
            confirm,
            Message::Member {
                event: MemberEvent::Confirm {
                    confirmation: 1,
                    ..
                },
                ..
            }
        ));
        control.command(confirm.clone()).unwrap();
    }
    for (index, (member, frame)) in members.iter_mut().zip(frame_b).enumerate() {
        assert_eq!(frame.context, frame_a[index].context);
        assert_ne!(frame.lane.demand, frame_a[index].lane.demand);
        assert_ne!(frame.lane.publication, frame_a[index].lane.publication);
        assert_eq!(control.snapshot(index).unwrap().sent, Some(frame));
        let (repaint, sent) = member.update(2);
        let sent = sent.expect("Confirm alone makes the static frame pending");
        assert!(repaint, "Confirm grants a submission for output {index}");
        assert_eq!(sent.lane, frame.lane, "same demand and publication");
        assert_eq!(sent.context.confirmation, 1);
    }
    forward_events(&mut fixture.runtime.peer);
    for (member, deadline) in fixture.server().group_candidates["desk"]
        .members
        .iter()
        .zip(deadlines)
    {
        assert_eq!(member.deadline, Some(deadline));
        assert!(
            Instant::now() < deadline,
            "confirmation arrived within the gate"
        );
    }
    fixture.server().poll_group_candidates().unwrap();
    let candidate = &fixture.server().group_candidates["desk"];
    assert_eq!(candidate.candidate_phase, Some(CandidatePhase::RetiringOld));
    for member in &candidate.members {
        assert!(member.actual_confirmed);
        assert_eq!(member.historical_presents, 2, "A and confirmed B");
        assert_eq!(member.deadline, None);
    }
    fixture.retire_running();
    fixture.server().poll_groups().unwrap();
    assert_eq!(
        receive(&mut fixture.runtime.peer, 4096).unwrap()["command"],
        "permit-audio"
    );

    for (member, confirm) in members.iter_mut().zip(confirms) {
        control.command(confirm).unwrap();
        assert_eq!(member.update(2), (false, None), "duplicate Confirm is idle");
    }
    assert!(
        received.try_recv().is_err(),
        "duplicate Confirm emits no event"
    );
    let server = fixture.server();
    server.poll_groups().unwrap();
    assert!(server.group_candidates.is_empty());
    let group = &server.groups["desk"];
    assert_eq!(group.worker.ticket.request, request);
    assert!(!group.stopping && !group.crashed && group.error.is_none());
    for member in &group.members {
        let output = &member.expected.address.output;
        assert_eq!(member.stage, MemberStage::Active, "{output}");
        assert!(member.actual_confirmed && member.committed, "{output}");
        assert!(
            !member.stop_requested && member.deadline.is_none(),
            "{output}"
        );
        assert_eq!(member.historical_presents, 2, "{output}");
        assert_eq!(server.desired[output].project, project);
        let state = &server.state.outputs[output];
        assert!(state.running && state.last_failure.is_none(), "{output}");
        assert_eq!(state.confirmed.as_ref().unwrap().project, project);
        assert!(!server.rejections.armed(output), "{output}");
        let terminal_events: Vec<_> = server
            .events
            .iter()
            .filter(|event| {
                matches!(event, Event::Transaction { output: name, phase, .. }
                if name == output && *phase != TransactionPhase::Offered)
            })
            .collect();
        assert!(
            matches!(terminal_events.as_slice(), [Event::Transaction {
                phase: TransactionPhase::Committed,
                revision,
                message: None,
                applied: Some(Applied::FirstFrame),
                ..
            }] if *revision == accepted),
            "{output} must commit once without rollback: {terminal_events:?}"
        );
    }
}

#[test]
fn shared_runtime_owned_member_gate_timeout_keeps_root_and_sibling_live() {
    let mut fixture = RuntimeFixture::new();
    fixture.bind_and_prepare(0);
    fixture.bind_and_prepare(1);
    fixture.advance().unwrap();
    let _ = receive(&mut fixture.peer, 4096).unwrap();
    let _ = receive(&mut fixture.peer, 4096).unwrap();
    let group = fixture.group.as_mut().unwrap();
    let root = group.worker.ticket;
    group.members[0].deadline = Some(Instant::now() - Duration::from_secs(1));
    fixture.advance().unwrap();
    let action = receive(&mut fixture.peer, 4096).unwrap();
    assert_eq!(action["command"], "shared-stop-member");
    assert_eq!(action["output"], "A");
    let group = fixture.group.as_ref().unwrap();
    assert_eq!(group.worker.ticket, root);
    assert!(!group.stopping);
    assert_eq!(group.members[0].stage, MemberStage::Detaching);
    assert_eq!(group.members[1].stage, MemberStage::Submitted);
    assert!(group.worker.exit.is_none());
    assert!(
        fixture.base.server.state.outputs["A"]
            .last_failure
            .is_some()
    );
}

#[test]
fn shared_runtime_owned_actual_member_detach_preserves_root_and_other_member_context() {
    let mut fixture = RuntimeFixture::new();
    fixture.bind_and_prepare(0);
    fixture.bind_and_prepare(1);
    let group = fixture.group.as_mut().unwrap();
    let root = group.worker.ticket;
    let sibling = group.members[1].expected.clone();
    group.stop_member(0, 9).unwrap();
    let _ = receive(&mut fixture.peer, 4096).unwrap();
    let (server, group) = fixture.parts();
    let member = &mut group.members[0];
    let request = wlr_platform::VisualWithdrawalRequest {
        sequence: 9,
        expected: member.expected.current.unwrap().binding,
    };
    member.expected.withdrawal = Some(request);
    let receipt = wlr_platform::VisualWithdrawalReceipt {
        request,
        binding: request.expected,
    };
    let message = Message::Member {
        address: member.expected.address.clone(),
        event: MemberEvent::Detached(receipt),
    };
    server.group_member_event(group, message).unwrap();
    assert_eq!(group.members[0].visual_receipt, Some(receipt));
    assert_eq!(group.members[0].stage, MemberStage::Detached);
    assert_eq!(group.members[1].expected, sibling);
    assert_eq!(group.worker.ticket, root);
    assert!(!group.stopping);
    assert!(group.source_clean.is_none());
    assert!(group.worker.clean.is_none());
    assert!(server.state.outputs["A"].pending.is_none());
    assert!(server.state.outputs["B"].pending.is_some());
}

#[test]
fn shared_root_event_error_preserves_prefix_and_later_retirement() {
    use std::io::Write as _;

    for malformed in [true, false] {
        let mut fixture = RuntimeFixture::new();
        let group = fixture.group.as_mut().unwrap();
        group.profile = false;
        let request = group.worker.ticket.request;
        let rate = json!({"event":"playback-rate","request":request,"rate":150});
        let stale = json!({"event":"shared-profile-prepared","request":request + 1}).to_string();
        let bad = if malformed { "invalid JSON" } else { &stale };
        let prepared = json!({"event":"shared-profile-prepared","request":request});
        let reason = "content refused Shared";
        let retired = json!({"event":"retired","request":request,"clean":true,"ok":false,
            "refusal":SHARED_CONTENT_REFUSAL,"error":reason});
        fixture
            .peer
            .write_all(format!("{rate}\n{bad}\n{prepared}\n{retired}\n").as_bytes())
            .unwrap();

        let (server, group) = fixture.parts();
        let error = server.group_events(group).unwrap_err();
        if malformed {
            assert!(error.is::<serde_json::Error>(), "{error:#}");
        } else {
            assert_eq!(error.to_string(), "stale group root event");
        }
        assert_eq!(
            group.worker.applied_rate,
            wlr_control::protocol::PlaybackRate::from_hundredths(150)
        );
        assert!(!group.profile);
        assert_eq!(group.worker.clean, Some(true));
        assert!(group.terminal.refused.is_none());
        assert!(group.worker.error.is_none());
        assert!(group.terminal.source_receipt_required);
        assert!(group.dirty);
    }
}

#[test]
fn malformed_group_line_preserves_source_and_root_cleanup() {
    use std::io::Write as _;

    for signal_shutdown in [false, true] {
        let mut fixture = RuntimeFixture::new();
        let request = fixture.group.as_ref().unwrap().worker.ticket.request;
        let source = json!({"event":"shared-source-retired","request":request,"clean":true});
        let root = json!({"event":"retired","request":request,"clean":true,"ok":true});
        fixture
            .peer
            .write_all(format!("invalid JSON\n{source}\n{root}\n").as_bytes())
            .unwrap();

        let (server, group) = fixture.parts();
        if signal_shutdown {
            server.begin_shutdown();
        }
        assert_eq!(server.recovery.signal_shutdown(), signal_shutdown);

        let error = server.group_events(group).unwrap_err();
        assert!(error.is::<serde_json::Error>(), "{error:#}");
        assert_eq!(group.source_clean, Some(true), "signal: {signal_shutdown}");
        assert_eq!(group.worker.clean, Some(true), "signal: {signal_shutdown}");
        server.group_events(group).unwrap();
    }
}

#[test]
fn shared_compositor_loss_receipt_is_validated_even_after_a_bad_line() {
    use std::io::Write as _;

    for ok in [true, false] {
        for malformed_prefix in [false, true] {
            let mut fixture = RuntimeFixture::new();
            let request = fixture.group.as_ref().unwrap().worker.ticket.request;
            let receipt = json!({"event":"retired","request":request,
                "ok":ok,"clean":true,"cause":"compositor-lost","error":"Wayland connection lost"});
            let prefix = if malformed_prefix {
                "invalid JSON\n"
            } else {
                ""
            };
            fixture
                .peer
                .write_all(format!("{prefix}{receipt}\n").as_bytes())
                .unwrap();

            let (server, group) = fixture.parts();
            let result = server.group_events(group);
            if malformed_prefix {
                assert!(result.unwrap_err().is::<serde_json::Error>());
                assert!(group.worker.error.is_none());
            } else if ok {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "successful retirement has a failure cause"
                );
            } else {
                result.unwrap();
                assert_eq!(
                    group.worker.error.as_deref(),
                    Some("Wayland connection lost")
                );
            }
            assert_eq!(group.worker.clean, (!ok).then_some(true), "{receipt}");
            assert_eq!(group.worker.compositor_lost, !ok, "{receipt}");
        }
    }
}

#[test]
fn shared_content_refusal_requires_a_valid_clean_retirement() {
    use std::io::Write as _;

    for (field, value, expected_clean) in [
        ("clean", json!(false), Some(false)),
        ("cause", json!("unknown-cause"), None),
        ("ok", json!(true), None),
        ("ok", Value::Null, None),
        ("refusal", json!(42), None),
    ] {
        for malformed_prefix in [false, true] {
            let mut fixture = RuntimeFixture::new();
            let request = fixture.group.as_ref().unwrap().worker.ticket.request;
            let mut receipt = json!({"event":"retired","request":request,"ok":false,
                "clean":true,"refusal":SHARED_CONTENT_REFUSAL,"error":"content refused Shared"});
            receipt[field] = value.clone();
            let prefix = if malformed_prefix {
                "invalid JSON\n"
            } else {
                ""
            };
            fixture
                .peer
                .write_all(format!("{prefix}{receipt}\n").as_bytes())
                .unwrap();

            let (server, group) = fixture.parts();
            let result = server.group_events(group);
            if malformed_prefix || expected_clean.is_none() {
                assert!(result.is_err());
            } else {
                result.unwrap();
            }
            assert_eq!(group.worker.clean, expected_clean, "{receipt}");
            assert!(group.terminal.refused.is_none(), "{receipt}");
        }
    }
}

#[test]
fn shared_signal_shutdown_observes_member_detach_after_a_bad_line() {
    use std::io::Write as _;

    let mut fixture = RuntimeFixture::with_root(true);
    fixture.bind_and_prepare(0);
    let group = fixture.group.as_mut().unwrap();
    let root = group.worker.ticket.request;
    let nonce = 9;
    group.stop_member(0, nonce).unwrap();
    group.stop_member(1, nonce).unwrap();
    let bound = &group.members[0].expected;
    let withdrawal = wlr_platform::VisualWithdrawalRequest {
        sequence: nonce,
        expected: bound.current.unwrap().binding,
    };
    let receipt = wlr_platform::VisualWithdrawalReceipt {
        request: withdrawal,
        binding: withdrawal.expected,
    };
    let detached = Message::Member {
        address: bound.address.clone(),
        event: MemberEvent::Detached(receipt),
    };
    let unbound = &group.members[1].expected.address;
    let failed = Message::Member {
        address: unbound.clone(),
        event: MemberEvent::MemberFailed("queued member error".into()),
    };
    let member_event = |message: Message| {
        let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
        json!({"event":"shared-member","request":root,"message":message})
    };
    let stop_target = json!({"event":"shared-member-stop-target","request":root,
        "output":bound.address.output,"member_request":bound.address.ticket.request,
        "member_connection":bound.address.ticket.connection,
        "withdrawal":crate::manager_visual::request_value(withdrawal)});
    let cancelled = json!({"event":"shared-member-unbound-cancelled","request":root,
        "output":unbound.output,"member_request":unbound.ticket.request,
        "member_connection":unbound.ticket.connection});
    let failed = member_event(failed);
    let detached = member_event(detached);
    let bad = "invalid JSON";
    let primary = bounded(&serde_json::from_str::<Value>(bad).unwrap_err().into());
    fixture
        .peer
        .write_all(format!("{stop_target}\n{bad}\n{failed}\n{detached}\n{cancelled}\n").as_bytes())
        .unwrap();

    let (server, group) = fixture.parts();
    server.begin_shutdown();
    assert!(server.recovery.signal_shutdown());
    group.request_stop().unwrap();
    for member in &mut group.members {
        member.deadline = Some(Instant::now());
    }
    server.observe_group_shutdown(group).unwrap();
    server.advance_group_retirement(group).unwrap();

    assert_eq!(group.worker.error.as_deref(), Some(primary.as_str()));
    assert_eq!(group.members[0].stage, MemberStage::Detached);
    assert_eq!(group.members[0].visual_receipt, Some(receipt));
    assert_eq!(group.members[1].stage, MemberStage::CancelledUnbound);
    for output in ["A", "B"] {
        assert!(
            server.state.outputs[output].last_failure.is_none(),
            "{output}"
        );
        assert!(
            server.state.outputs[output].recovery_required.is_none(),
            "{output}"
        );
    }
}

#[test]
fn shared_runtime_owned_group_stop_preserves_source_receipt_until_group_drains_stream() {
    let mut fixture = RuntimeFixture::new();
    let root = fixture.group.as_ref().unwrap().worker.ticket;
    send(
        &mut fixture.peer,
        &json!({"event":"shared-source-retired","request":root.request,"clean":false}),
    )
    .unwrap();
    fixture.group.as_mut().unwrap().stop().unwrap();
    // stop() never invokes generic retirement drain, which cannot classify this fact.
    assert_eq!(fixture.group.as_ref().unwrap().source_clean, None);
    let _ = fixture.advance();
    assert_eq!(fixture.group.as_ref().unwrap().source_clean, Some(false));
    assert_ne!(fixture.group.as_ref().unwrap().worker.clean, Some(true));
}

#[cfg(target_os = "linux")]
#[test]
fn late_shared_refusal_does_not_split_failed_candidate() {
    use std::io::Write as _;
    use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};

    let mut fixture = mbb::MbbFixture::new();
    fixture.arm();
    let outputs = ["A", "B"].map(String::from);
    fixture.server().owe_transactions(&outputs.clone().into());

    let request = fixture.candidate;
    let bad = "invalid JSON";
    let primary = bounded(&serde_json::from_str::<Value>(bad).unwrap_err().into());
    let retired = json!({"event":"retired","request":request,"clean":true,"ok":false,
        "refusal":SHARED_CONTENT_REFUSAL,"error":"content refused Shared"});
    fixture
        .runtime
        .peer
        .write_all(format!("{bad}\n{retired}\n").as_bytes())
        .unwrap();

    let server = fixture.server();
    server.poll_group_candidates().unwrap();
    let candidate = &server.group_candidates["desk"];
    assert_eq!(candidate.worker.clean, Some(true));
    assert_eq!(candidate.worker.error.as_deref(), Some(primary.as_str()));
    assert!(candidate.terminal.refused.is_none());
    assert!(!server.separating.contains("desk"));
    for name in outputs {
        assert!(
            !server.launches.contains(&Launch::Output(name.clone())),
            "{name}"
        );
        assert!(
            server.events.iter().any(|event| matches!(
                event,
                Event::Transaction {
                    output,
                    phase: TransactionPhase::Failed,
                    code: Some(RejectedCode::ActivationFailed),
                    message: Some(message),
                    ..
                } if output == &name && message == &primary
            )),
            "{name}: {:?}",
            server.events
        );
    }
}

#[test]
fn shared_runtime_owned_stale_confirmed_present_remains_history_without_new_gate() {
    let mut fixture = RuntimeFixture::new();
    fixture.bind_and_prepare(0);
    fixture.advance().unwrap();
    let _ = receive(&mut fixture.peer, 4096).unwrap();
    fixture.present(0, 0).unwrap();
    let _ = receive(&mut fixture.peer, 4096).unwrap();
    let (server, group) = fixture.parts();
    let member = &mut group.members[0];
    let old = member.expected.current.unwrap();
    member.contexts.push_back(old);
    member.expected.current = None;
    member.expected.current_lane = None;
    member.stage = MemberStage::Waiting;
    let message = Message::Member {
        address: member.expected.address.clone(),
        event: MemberEvent::FirstPresent(SentFrame {
            context: old,
            lane: LaneSample {
                lifetime: 1,
                generation: 1,
                demand: 0,
                publication: [1, 2],
            },
        }),
    };
    server.group_member_event(group, message).unwrap();
    assert!(!group.members[0].actual_confirmed);
    assert_eq!(group.members[0].stage, MemberStage::Waiting);
    assert_eq!(group.members[0].historical_presents, 2);
    assert!(!group.audio_permitted);
}

#[test]
fn shared_runtime_owned_last_visual_detach_stops_root_but_does_not_invent_source_cleanup() {
    let mut fixture = RuntimeFixture::new();
    fixture.bind_and_prepare(0);
    fixture.bind_and_prepare(1);
    for index in 0..2 {
        let (server, group) = fixture.parts();
        let member = &mut group.members[index];
        let request = wlr_platform::VisualWithdrawalRequest {
            sequence: 10 + index as u64,
            expected: member.expected.current.unwrap().binding,
        };
        member.expected.withdrawal = Some(request);
        member.stop_requested = true;
        member.stage = MemberStage::Detaching;
        let message = Message::Member {
            address: member.expected.address.clone(),
            event: MemberEvent::Detached(wlr_platform::VisualWithdrawalReceipt {
                request,
                binding: request.expected,
            }),
        };
        server.group_member_event(group, message).unwrap();
    }
    fixture.advance().unwrap();
    let group = fixture.group.as_ref().unwrap();
    assert!(group.stopping);
    assert_eq!(group.worker.stage, Stage::Retiring);
    assert!(
        group
            .members
            .iter()
            .all(|member| member.visual_receipt.is_some())
    );
    assert_eq!(group.source_clean, None);
    assert_eq!(group.worker.clean, None);
    let stopped = receive(&mut fixture.peer, 4096).unwrap();
    assert_eq!(stopped["command"], "stop");
}

#[test]
fn shared_runtime_owned_stop_error_still_persists_member_intent_and_preserves_other_owner() {
    use wlr_control::protocol::{Event, RejectedCode, Reply, ServerFrame, TransactionPhase};

    let mut fixture = RuntimeFixture::new();
    let group = fixture.group.take().unwrap();
    let pid = group.worker.owned.id();
    let document = json!({"version":11,"assignments":group.specification.members.iter().map(|member|member.value().unwrap()).collect::<Vec<_>>(),
        "groups":[{"id":"desk","members":["A","B"]}]});
    fixture.base.server.shared_desired =
        Some(Config::parse_shared_v2(&serde_json::to_vec(&document).unwrap()).unwrap());
    fixture
        .base
        .server
        .enabled
        .extend(["A".to_owned(), "B".to_owned()]);
    fixture.base.server.groups.insert("desk".into(), group);
    // Stop must not reopen a removed recipe: retirement uses exact held owners.
    fs::remove_dir_all(&fixture.base.server.desired["A"].project).unwrap();
    fixture.peer.shutdown(std::net::Shutdown::Both).unwrap();
    let accepted = fixture.base.server.revision + 1;
    let reply = run_accepted(
        &mut fixture.base.server,
        Request::Stop {
            outputs: outputs(Some("A")),
        },
    )
    .expect("the stop intent is saved despite the failed delivery");
    assert!(matches!(reply, ServerFrame::Result {
        reply: Reply::Accepted { revision, .. }, ..
    } if revision == accepted));
    let events = output_sets::transactions(&fixture.base.server);
    assert_eq!(events, [("A".to_owned(), TransactionPhase::Failed)]);
    assert!(fixture.base.server.events.iter().any(|event| matches!(event,
        Event::Transaction { output, revision, phase: TransactionPhase::Failed,
            code: Some(RejectedCode::ActivationFailed), message: Some(message), applied: None }
        if output == "A" && *revision == accepted && message.contains("Broken pipe")
    )));
    assert!(!fixture.base.server.enabled.contains("A"));
    assert!(fixture.base.server.enabled.contains("B"));
    let group = &fixture.base.server.groups["desk"];
    assert_eq!(group.worker.owned.id(), pid);
    assert!(group.members[0].stop_requested);
    assert!(!group.members[1].stop_requested);
    assert!(group.worker.clean.is_none());
    assert!(group.source_clean.is_none());
    let saved: Value =
        serde_json::from_slice(&fixture.base.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["enabled"], json!(["B"]));
    assert_eq!(
        saved["desired"]["version"],
        crate::config::document_version()
    );
    assert_eq!(saved["runtime_active"], true);
}

#[test]
fn shared_runtime_owned_root_exit_and_clean_ack_do_not_replace_missing_source_receipt() {
    let mut fixture = RuntimeFixture::new();
    let mut group = fixture.group.take().unwrap();
    group.worker.owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while group.worker.exit.is_none() && Instant::now() < deadline {
        group.worker.exit = group.worker.owned.try_wait().unwrap();
        if group.worker.exit.is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(group.worker.exit.is_some());
    // A synthetic wire ACK is deliberately insufficient: there is no source fact
    // and this CPU fixture has no kernel-held delegated-scope extinction proof.
    group.worker.clean = Some(true);
    group.stopping = true;
    fixture.base.server.groups.insert("desk".into(), group);
    assert!(fixture.base.server.poll_groups().is_err());
    let retained = &fixture.base.server.groups["desk"];
    assert_eq!(retained.source_clean, None);
    assert_eq!(retained.worker.clean, Some(true));
    assert!(
        retained
            .error
            .as_ref()
            .and_then(|problem| problem.message.as_deref())
            .is_some_and(|message| message.contains("source/cleanup"))
    );
    assert!(
        fixture
            .base
            .server
            .state
            .outputs
            .values()
            .all(|output| output.recovery_required.is_some())
    );
}

#[cfg(target_os = "linux")]
fn shared_failing_root_without_source_receipt(source_announced: bool) -> RuntimeFixture {
    let mut fixture = RuntimeFixture::build_with_worker(
        ProjectKind::Scene,
        None,
        super::super::tests::Fixture::failing_worker,
    );
    let mut group = fixture.group.take().unwrap();
    let ticket = group.worker.ticket;
    group.profile = false;
    group.worker.stage = Stage::Waiting;
    if source_announced {
        // The readiness event is still queued when SIGTERM starts retirement.
        send(
            &mut fixture.peer,
            &json!({"event":"shared-profile-prepared","request":ticket.request,"sequence":1}),
        )
        .unwrap();
    }
    send(&mut fixture.peer, &json!({"event":"retired","request":ticket.request,"clean":true,"ok":false,"error":"controlled Shared root error"})).unwrap();
    let server = &mut fixture.base.server;
    server
        .recovery
        .test_hold_removable_generation(&group.owner.output, ticket, &fixture.base.root);
    server.groups.insert("desk".into(), group);
    server.persist(None, true).unwrap();
    fixture
}

#[cfg(target_os = "linux")]
#[test]
fn shared_root_failing_after_source_created_without_source_receipt_is_unclean() {
    let mut fixture = shared_failing_root_without_source_receipt(true);
    let server = &mut fixture.base.server;
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .expect_err("an announced Shared source owes its own receipt");
    assert!(server.recovery.shutdown_unclean());
    assert!(server.owns_nothing());
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], true);
    let failure = saved["failures"]["A"]["message"].as_str().unwrap();
    assert!(
        failure.contains("controlled Shared root error"),
        "{failure}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn shared_root_failing_before_source_created_with_empty_scope_is_clean() {
    let mut fixture = shared_failing_root_without_source_receipt(false);
    let server = &mut fixture.base.server;
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    assert!(!server.recovery.shutdown_unclean());
    assert!(server.owns_nothing());
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], false);
    let failure = saved["failures"]["A"]["message"].as_str().unwrap();
    assert!(
        failure.contains("controlled Shared root error"),
        "{failure}"
    );
    let history = server.group_history();
    assert_eq!(history[0]["clean_ack"], true);
    assert_eq!(history[0]["source_retired_clean"], Value::Null);
    assert_eq!(history[0]["scope_terminal"]["kind"], "scope-extinct");
    assert_eq!(history[0]["process_exit"], WorkerExit::Code(3).value());
}

/// A Shared process the plan puts A and B in needs the verified
/// delegated-v1 scope: without it the command core refuses before the offer
/// and the intent, and nothing is saved, owned or started.
#[test]
fn shared_runtime_owned_explicit_group_refuses_unfenced_legacy_before_offer_or_intent() {
    let mut fixture = super::super::tests::Fixture::new();
    let a = fixture.assignment("A");
    let mut b = a.clone();
    b.output = "B".into();
    fixture.install(vec![a.clone(), b.clone()]);
    let before = fixture.server.store.read().unwrap();
    let revision = fixture.server.revision;
    let mut next = fixture.server.desired_edit();
    next.groups
        .push(crate::manager_runtime::group_edit::GroupEntry {
            id: "desk".into(),
            members: vec!["A".into(), "B".into()],
        });
    let error = fixture
        .server
        .check_transition(
            crate::manager_runtime::Activation::Apply,
            &next,
            &["A", "B"].map(String::from).into(),
            &Default::default(),
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("verified delegated-v1"),
        "{error:#}"
    );
    assert_eq!(fixture.server.revision, revision);
    assert_eq!(fixture.server.store.read().unwrap(), before);
    assert!(fixture.server.shared_desired.is_none());
    assert!(fixture.server.groups.is_empty());
    assert!(fixture.server.audio.is_empty());
    assert!(!fixture.server.recovery.has_owners());
    assert!(
        fixture
            .server
            .state
            .outputs
            .values()
            .all(|output| output.pending.is_none())
    );
}

#[test]
fn shared_runtime_owned_visual_event_is_published_before_concurrent_member_stop_target() {
    let assignments=Config::parse(br#"{"version":11,"assignments":[{"output":"A","project":"/publication-fixture"},{"output":"B","project":"/publication-fixture"}]}"#).unwrap().assignments;
    let (events, received) = WorkerEvents::channel(16).unwrap();
    let control = Control::new(
        Ticket {
            request: 90,
            connection: 0,
        },
        assignments
            .into_iter()
            .enumerate()
            .map(|(index, assignment)| {
                (
                    assignment,
                    Ticket {
                        request: index as u64 + 1,
                        connection: 0,
                    },
                )
            })
            .collect(),
        events,
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    let (paused, pause) = mpsc::sync_channel(1);
    let (resume, continue_publish) = mpsc::sync_channel(1);
    *control.before_visual_publish.lock().unwrap() = Some(VisualPublicationPause {
        paused,
        resume: continue_publish,
    });
    let visual_control = Arc::clone(&control);
    let visual = std::thread::spawn(move || visual_control.visual(0, binding(1)));
    pause.recv_timeout(Duration::from_secs(2)).unwrap();
    let (attempting, attempt) = mpsc::sync_channel(1);
    let stop_control = Arc::clone(&control);
    let stopping = std::thread::spawn(move || {
        attempting.send(()).unwrap();
        stop_control.stop_member(
            "A",
            Ticket {
                request: 1,
                connection: 0,
            },
            12,
        )
    });
    attempt.recv_timeout(Duration::from_secs(2)).unwrap();
    // Deterministic lock observation, not a timing-based hope that Stop lost a race.
    let held = matches!(
        control.members[0].try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    );
    resume.send(()).unwrap();
    visual.join().unwrap().unwrap();
    stopping.join().unwrap().unwrap();
    assert!(
        held,
        "visual state must stay locked until event publication"
    );
    let first = received.recv_timeout(Duration::from_secs(2)).unwrap();
    let second = received.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(first["event"], "shared-member");
    assert!(matches!(
        Message::parse(&serde_json::to_vec(&first["message"]).unwrap()).unwrap(),
        Message::Member {
            event: MemberEvent::VisualState { .. },
            ..
        }
    ));
    assert_eq!(second["event"], "shared-member-stop-target");
    assert_eq!(second["withdrawal"]["nonce"], 12);
    assert_eq!(
        second["withdrawal"]["expected"],
        crate::manager_visual::binding_value(binding(1))
    );
    assert!(control.snapshot(1).unwrap().current.is_none());
}

// Historical-record controls use synthetic receipt samples, never native proof.
#[test]
fn shared_history_record_survives_actual_owned_root_removal_without_inventing_missing_facts() {
    let mut fixture = RuntimeFixture::new();
    let mut group = fixture.group.take().unwrap();
    let generation = group.worker.ticket.request;
    let pid = group.worker.owned.id();
    group.worker.owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while group.worker.exit.is_none() && Instant::now() < deadline {
        group.worker.exit = group.worker.owned.try_wait().unwrap();
        if group.worker.exit.is_none() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(group.worker.exit.is_some_and(|exit| exit.success()));
    // Synthetic clean ACK/source frames exercise the existing completion branch;
    // this CPU fixture has no native scope or actor and must not gain such facts.
    group.worker.clean = Some(true);
    group.source_clean = Some(true);
    group.stopping = true;
    fixture.base.server.groups.insert("desk".into(), group);
    fixture.base.server.poll_groups().unwrap();
    assert!(fixture.base.server.groups.is_empty());
    let status = fixture.base.server.status().unwrap();
    assert_eq!(status["groups"], json!([]));
    assert_eq!(status["group_history"].as_array().unwrap().len(), 1);
    let record = &status["group_history"][0];
    assert_eq!(record["historical"], true);
    assert_eq!(record["generation"], generation);
    assert_eq!(record["pid"], pid);
    assert_eq!(record["source_retired_clean"], true);
    assert_eq!(record["clean_ack"], true);
    assert!(record["scope_terminal"].is_null());
    assert!(record["audio_terminal"].is_null());
    assert_eq!(record["audio_started"], false);
    assert_eq!(record["members"].as_array().unwrap().len(), 2);
    let saved: Value =
        serde_json::from_slice(&fixture.base.server.store.read().unwrap().unwrap()).unwrap();
    assert!(
        saved.get("group_history").is_none(),
        "history must not become a durable proof/log"
    );
}

#[test]
fn shared_history_observations_match_generation_and_preserve_unclean_failure_separately() {
    let mut fixture = RuntimeFixture::new();
    let mut group = fixture.group.take().unwrap();
    let generation = group.worker.ticket.request;
    let output = group.owner.output.clone();
    group.source_clean = Some(false);
    group.error = Some(wlr_control::protocol::Problem::new(
        wlr_control::protocol::ProblemCode::ProcessExited,
        "first source failure",
    ));
    group.audio_started = true;
    fixture.base.server.groups.insert("desk".into(), group);
    let scope = json!({"kind":"scope-extinct","request":generation,"output":output,"scope":{"epoch":"synthetic","name":"generation","device":1,"inode":2},
        "clean_receipt":null,"root_created":true,"root_exit":null,"failure":"unclean source","orphan_wait":"not-claimed"});
    fixture
        .base
        .server
        .observe_group_scope(&output, generation + 1, scope.clone());
    fixture
        .base
        .server
        .observe_group_audio(&output, generation + 1, generation + 1, None);
    fixture
        .base
        .server
        .observe_group_audio(&output, generation, generation + 1, None);
    assert!(fixture.base.server.groups["desk"].terminal.scope.is_none());
    assert!(fixture.base.server.groups["desk"].terminal.audio.is_none());
    fixture
        .base
        .server
        .observe_group_scope(&output, generation, scope.clone());
    fixture.base.server.observe_group_audio(
        &output,
        generation,
        generation,
        Some("actual joined operational fault"),
    );
    let group = fixture.base.server.groups.remove("desk").unwrap();
    fixture
        .base
        .server
        .retain_group_terminal(&group, Completion::ScopeExtinction);
    fixture
        .base
        .server
        .retain_group_terminal(&group, Completion::CleanRetirement);
    let history = fixture.base.server.group_history();
    assert_eq!(history.len(), 1);
    let record = &history[0];
    assert_eq!(record["generation"], generation);
    assert_eq!(record["completion"], "scope-extinction");
    assert_eq!(record["source_retired_clean"], false);
    assert!(record["clean_ack"].is_null());
    assert!(record["process_exit"].is_null());
    assert_eq!(record["error"], "first source failure");
    assert_eq!(record["scope_terminal"], scope);
    assert_eq!(record["audio_terminal"]["actor_epoch"], generation);
    assert_eq!(
        record["audio_terminal"]["operational_fault"],
        "actual joined operational fault"
    );
    assert_eq!(
        record["members"][0]["ticket"]["request"],
        group.members[0].expected.address.ticket.request
    );
    fixture.group = Some(group);
}

#[test]
fn shared_history_is_bounded_to_latest_eight_unique_completed_generations() {
    let mut fixture = RuntimeFixture::new();
    let mut group = fixture.group.take().unwrap();
    group.specification.id = "g".repeat(64);
    group.owner.output = format!("@shared:{}", group.specification.id);
    while group.members.len() < 4 {
        let index = group.members.len();
        let mut expected = group.members[0].expected.clone();
        expected.address.ticket.request = 20 + index as u64;
        group.members.push(GroupMember {
            expected,
            stage: MemberStage::Waiting,
            committed: false,
            stop_requested: false,
            stop_nonce: None,
            historical_presents: 0,
            actual_confirmed: false,
            visual_receipt: None,
            contexts: std::collections::VecDeque::new(),
            deadline: None,
            applied_interval: None,
            frame_stats: None,
        });
    }
    for (index, member) in group.members.iter_mut().enumerate() {
        let output = format!("M{index}{}", "x".repeat(253)); // Config's 255-byte name cap.
        member.expected.address.output = output.clone();
        member.expected.assignment.output = output;
        let binding = crate::manager_visual::binding(
            &json!({"connection":u64::MAX,"surface":u64::MAX,"geometry":u64::MAX,
            "physical":[16384,16384],"logical":[16384,16384],"scale120":960}),
        )
        .unwrap();
        member.expected.current = Some(FrameContext {
            binding,
            sequence: u64::MAX,
            confirmation: u64::MAX,
        });
        let request = wlr_platform::VisualWithdrawalRequest {
            sequence: u64::MAX,
            expected: binding,
        };
        member.visual_receipt = Some(wlr_platform::VisualWithdrawalReceipt { request, binding });
        member.historical_presents = u64::MAX;
    }
    // Worst escaped diagnostic characters at existing per-field producer caps.
    group.error = Some(wlr_control::protocol::Problem::new(
        wlr_control::protocol::ProblemCode::ProcessExited,
        "\0".repeat(2048),
    ));
    group.worker.error = Some("\0".repeat(2048));
    group.worker.degraded = Some("\0".repeat(2048));
    group.audio_started = true;
    let oversized_fault = "\0".repeat(5000);
    for generation in 100..110 {
        // Synthetic identities exercise only collection/size, never native proof.
        group.worker.ticket.request = generation;
        for member in &mut group.members {
            member.expected.address.group = GroupGeneration::new(generation).unwrap();
        }
        group.terminal.audio = None;
        let output = group.owner.output.clone();
        fixture.base.server.groups.insert("desk".into(), group);
        fixture.base.server.observe_group_audio(
            &output,
            generation,
            generation,
            Some(&oversized_fault),
        );
        group = fixture.base.server.groups.remove("desk").unwrap();
        let receipt = group.terminal.audio.as_ref().unwrap();
        assert_eq!(
            receipt["operational_fault"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            1024
        );
        assert_eq!(receipt["operational_fault_truncated"], true);
        assert!(!receipt["operational_fault"].is_null());
        fixture
            .base
            .server
            .retain_group_terminal(&group, Completion::CleanRetirement);
        fixture
            .base
            .server
            .retain_group_terminal(&group, Completion::ScopeExtinction);
    }
    let history = fixture.base.server.group_history();
    assert_eq!(history.len(), 8);
    assert_eq!(
        history
            .iter()
            .map(|record| record["generation"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        (102..110).collect::<Vec<_>>()
    );
    assert!(
        history.iter().all(
            |record| record["historical"] == true && record["completion"] == "clean-retirement"
        )
    );
    assert!(
        history
            .iter()
            .all(|record| record["source_retired_clean"].is_null()
                && record["clean_ack"].is_null()
                && record["scope_terminal"].is_null())
    );
    let config = |dependencies: usize| {
        let roots: Vec<_> = (0..dependencies)
            .map(|index| json!([format!("d{index}"), format!("/{}", "d".repeat(4095))]))
            .collect();
        let assignments:Vec<_>=(0..32).map(|index|json!({"output":format!("C{index}"),"project":format!("/{}","p".repeat(1023)),"dependencies":roots})).collect();
        Config::parse(
            &serde_json::to_vec(&json!({"version":11,"assignments":assignments})).unwrap(),
        )
        .unwrap()
    };
    let large = config(3);
    fixture.base.server.state = Manager::restore(large.clone());
    fixture.base.server.desired = large
        .assignments
        .into_iter()
        .map(|assignment| (assignment.output.clone(), assignment))
        .collect();
    let status = fixture.base.server.status().unwrap();
    let bytes = serde_json::to_vec(&status).unwrap();
    assert!(bytes.len() < MAX_BYTES);
    assert!(bytes.len() < MAX_BYTES, "wire newline also fits");
    let projected = status["group_history"].as_array().unwrap();
    let omitted = status["group_history_omitted"].as_u64().unwrap() as usize;
    assert!(omitted > 0 && !projected.is_empty());
    assert_eq!(projected.len() + omitted, 8);
    assert_eq!(projected.last().unwrap()["generation"], 109);
    assert_eq!(
        projected
            .iter()
            .map(|record| record["generation"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        ((102 + omitted as u64)..110).collect::<Vec<_>>()
    );
    assert_eq!(
        status["outputs"].as_array().unwrap().len(),
        32,
        "current facts not dropped"
    );
    let larger = config(4);
    fixture.base.server.state = Manager::restore(larger.clone());
    fixture.base.server.desired = larger
        .assignments
        .into_iter()
        .map(|assignment| (assignment.output.clone(), assignment))
        .collect();
    assert!(
        fixture
            .base
            .server
            .status()
            .unwrap_err()
            .to_string()
            .contains("newest historical record exceed byte limit")
    );
    assert_eq!(
        fixture.base.server.group_history().last().unwrap()["generation"],
        109,
        "refusal never erases latest record"
    );
    fixture.group = Some(group);
}

#[test]
fn shared_runtime_owned_group_sends_restore_nonblocking_after_success_and_broken_pipe() {
    let mut fixture = RuntimeFixture::new();
    let group = fixture.group.as_mut().unwrap();
    let stop = Message::StopGroup(GroupGeneration::new(group.worker.ticket.request).unwrap());
    group.send(stop.clone()).unwrap();
    assert!(
        rustix::fs::fcntl_getfl(&group.worker.stream)
            .unwrap()
            .contains(rustix::fs::OFlags::NONBLOCK)
    );
    group.stop_member(0, 11).unwrap();
    assert!(
        rustix::fs::fcntl_getfl(&group.worker.stream)
            .unwrap()
            .contains(rustix::fs::OFlags::NONBLOCK)
    );
    fixture.peer.shutdown(std::net::Shutdown::Both).unwrap();
    let first = group.send(stop).unwrap_err();
    assert_eq!(
        first.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::BrokenPipe
    );
    assert!(
        rustix::fs::fcntl_getfl(&group.worker.stream)
            .unwrap()
            .contains(rustix::fs::OFlags::NONBLOCK)
    );
    let second = group.stop_member(1, 12).unwrap_err();
    assert_eq!(
        second.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::BrokenPipe
    );
    assert!(
        rustix::fs::fcntl_getfl(&group.worker.stream)
            .unwrap()
            .contains(rustix::fs::OFlags::NONBLOCK)
    );
    assert!(group.worker.clean.is_none()); // delivery is not cleanup
}

#[test]
fn shared_static_confirm_ack_uses_one_native_fact_and_refuses_stale_frame_identity() {
    use std::cell::Cell;
    // Synthetic native input drives the actual worker/control/codec/manager
    // paths. This CPU control is not evidence that a compositor presented.
    for (case, expected) in [
        ("static", PresentConfirmation::Acknowledged),
        // The old native fact cannot certify the newer content or surface.
        // A repaint coalesces with any frame already pending on that lane.
        ("new-demand", PresentConfirmation::Repaint),
        ("new-publication", PresentConfirmation::Repaint),
        ("new-lifetime", PresentConfirmation::Repaint),
        ("new-generation", PresentConfirmation::Repaint),
        // A stopped or withdrawing output has no live presentation gate.
        ("withdrawal", PresentConfirmation::Idle),
        ("retired", PresentConfirmation::Idle),
        // Stop on the manager side arrives after the worker queues its ACK.
        ("late-stop", PresentConfirmation::Acknowledged),
        // Confirm did not open the live visual context.
        ("rebound", PresentConfirmation::Idle),
        ("stale-command", PresentConfirmation::Idle),
    ] {
        let mut fixture = RuntimeFixture::new();
        fixture.bind_and_prepare(0);
        fixture.advance().unwrap();
        let _activation = receive(&mut fixture.peer, 4096).unwrap();
        let group = fixture.group.as_ref().unwrap();
        let (events, received) = WorkerEvents::channel(32).unwrap();
        let control = Control::new(
            group.worker.ticket,
            group
                .members
                .iter()
                .map(|member| {
                    (
                        member.expected.assignment.clone(),
                        member.expected.address.ticket,
                    )
                })
                .collect(),
            events,
            wlr_platform::StopToken::default(),
        )
        .unwrap();
        let original = group.members[0].expected.current.unwrap();
        let address = group.members[0].expected.address.clone();
        control.visual(0, original.binding).unwrap();
        control.prepared(0).unwrap();
        control
            .command(Message::Member {
                address: address.clone(),
                event: MemberEvent::Activate {
                    sequence: original.sequence,
                    confirmation: 0,
                },
            })
            .unwrap();
        let lane = LaneSample {
            lifetime: 1,
            generation: 1,
            demand: 0,
            publication: [1, 1],
        };
        control.submit_test_frame(0, lane).unwrap();
        let sent = control.snapshot(0).unwrap().sent.unwrap();
        control
            .present_message(Message::Member {
                address: address.clone(),
                event: MemberEvent::FirstPresent(sent),
            })
            .unwrap();
        let native = received.try_iter().last().unwrap();
        let native = Message::parse(&serde_json::to_vec(&native["message"]).unwrap()).unwrap();
        let (server, group) = fixture.parts();
        server.group_member_event(group, native).unwrap();
        assert_eq!(group.members[0].historical_presents, 1);
        assert!(!group.members[0].actual_confirmed);
        let confirmation = group.members[0].expected.current.unwrap().confirmation;
        assert_eq!(confirmation, 1);
        let command = Message::Member {
            address: address.clone(),
            event: MemberEvent::Confirm {
                sequence: original.sequence,
                confirmation,
            },
        };
        if case == "rebound" {
            control.visual(0, binding(7)).unwrap();
            assert!(
                control.command(command).is_err(),
                "old Confirm must not acquire new visual binding"
            );
        } else if case == "stale-command" {
            assert!(
                control
                    .command(Message::Member {
                        address: address.clone(),
                        event: MemberEvent::Confirm {
                            sequence: original.sequence + 1,
                            confirmation
                        }
                    })
                    .is_err()
            );
            assert_eq!(
                control.snapshot(0).unwrap().current.unwrap().confirmation,
                0
            );
        } else {
            control.command(command).unwrap();
        }
        if case == "withdrawal" {
            control
                .stop_member(&address.output, address.ticket, 7)
                .unwrap();
        }
        if case == "retired" {
            control.command(Message::StopGroup(address.group)).unwrap();
        }
        if case == "new-publication" {
            control
                .submit_test_frame(
                    0,
                    LaneSample {
                        publication: [1, 2],
                        ..lane
                    },
                )
                .unwrap();
        }
        let identity = match case {
            "new-demand" => (lane.lifetime, lane.generation, lane.demand + 1),
            "new-lifetime" => (lane.lifetime + 1, lane.generation, lane.demand),
            "new-generation" => (lane.lifetime, lane.generation + 1, lane.demand),
            _ => (lane.lifetime, lane.generation, lane.demand),
        };
        while received.try_recv().is_ok() {}
        let source_confirmation = Cell::new(0);
        let result = control
            .confirm_presented(0, identity, |value| {
                assert!(
                    received.try_recv().is_err(),
                    "source confirmation must precede visible ACK/permit-audio"
                );
                source_confirmation.set(value);
            })
            .unwrap();
        assert_eq!(result, expected, "{case}");
        if expected == PresentConfirmation::Repaint {
            assert_eq!(
                control
                    .confirm_presented(0, identity, |_| panic!("{case}: duplicate confirmation"))
                    .unwrap(),
                PresentConfirmation::Idle,
                "{case}: one repaint per confirmed context"
            );
        }
        if expected != PresentConfirmation::Acknowledged {
            assert_eq!(
                source_confirmation.get(),
                0,
                "{case} must not permit source audio"
            );
            assert!(
                received.try_recv().is_err(),
                "{case} must not publish an ACK"
            );
            assert!(!fixture.group.as_ref().unwrap().members[0].actual_confirmed);
            if case == "new-publication" {
                fixture.present(0, 1).unwrap();
                let member = &fixture.group.as_ref().unwrap().members[0];
                assert!(
                    member.actual_confirmed,
                    "continuous/new publication retains genuine confirmation-1 path"
                );
                assert_eq!(member.historical_presents, 2);
            }
            continue;
        }
        assert_eq!(source_confirmation.get(), 1);
        let raw = received.try_recv().unwrap();
        let ack = Message::parse(&serde_json::to_vec(&raw["message"]).unwrap()).unwrap();
        assert!(
            matches!(ack, Message::Member { event: MemberEvent::ConfirmedPresent { sent: actual, confirmation: 1 }, .. } if actual == sent)
        );
        let (server, group) = fixture.parts();
        if case == "late-stop" {
            group.members[0].stop_requested = true;
            group.members[0].stage = MemberStage::Detaching;
            server.group_member_event(group, ack).unwrap();
            assert!(
                !group.members[0].actual_confirmed,
                "Stop wins over queued confirmation ACK"
            );
            assert_eq!(group.members[0].historical_presents, 1);
            assert_eq!(
                group.status(None)["members"][0]["confirmed_existing_native_frame"],
                false
            );
            assert_eq!(
                group.members[1].stage,
                MemberStage::Waiting,
                "late ACK cannot fail its sibling"
            );
            continue;
        }
        server.group_member_event(group, ack).unwrap();
        assert_eq!(
            group.members[0].historical_presents, 1,
            "ACK is not a second native event"
        );
        assert_eq!(
            group.members[0].expected.sent,
            Some(sent),
            "original frozen native fact is unchanged"
        );
        assert!(group.members[0].actual_confirmed);
        assert_eq!(
            control
                .confirm_presented(0, identity, |_| panic!("duplicate confirmation"))
                .unwrap(),
            PresentConfirmation::Idle
        );
        fixture.advance().unwrap();
        let _confirm_command = receive(&mut fixture.peer, 4096).unwrap();
        let permit = receive(&mut fixture.peer, 4096).unwrap();
        assert_eq!(permit["command"], "permit-audio");
        let group = fixture.group.as_ref().unwrap();
        assert_eq!(group.members[0].stage, MemberStage::Active);
        assert_eq!(group.members[0].historical_presents, 1);
        assert_eq!(
            group.status(None)["members"][0]["confirmed_existing_native_frame"],
            true
        );
        let group = fixture.group.as_mut().unwrap();
        group.members[0].stop_requested = true;
        assert_eq!(
            group.status(None)["members"][0]["confirmed_existing_native_frame"],
            false,
            "Stop makes the receipt historical"
        );
        group.members[0].stop_requested = false;
        group.members[0]
            .expected
            .current_lane
            .as_mut()
            .unwrap()
            .demand += 1;
        assert_eq!(
            group.status(None)["members"][0]["confirmed_existing_native_frame"],
            false,
            "new publication is not the old confirmed native frame"
        );
    }
}

/// Backlog 1/27: the accepted Shared ExecStop transaction. Authorization of the
/// actual ExecStop peer is covered by the epoch tests; here an accepted quiesce
/// runs the real bounded `terminate` over the group roots. Returns the saved
/// dirty boot Store document the transaction must preserve.
#[cfg(target_os = "linux")]
fn accept_shared_quiesce(fixture: &mut RuntimeFixture) -> Value {
    let server = &mut fixture.base.server;
    let directory = server.directory.clone();
    let group = fixture.group.take().unwrap();
    server.groups.insert(group.specification.id.clone(), group);
    let mut groups = Vec::new();
    server.enabled.clear();
    for group in server.groups.values() {
        let members: Vec<_> = group
            .specification
            .members
            .iter()
            .map(|assignment| assignment.output.clone())
            .collect();
        groups.push(json!({"id":group.specification.id,"members":members}));
        server.enabled.extend(members);
    }
    let mut desired: Value = serde_json::from_slice(
        &Config {
            assignments: server.desired.values().cloned().collect(),
        }
        .encode()
        .unwrap(),
    )
    .unwrap();
    desired["groups"] = Value::Array(groups);
    // Groups are the topology plan's, built the way the plan builds them.
    let shared = Config::parse_shared_v2(&serde_json::to_vec(&desired).unwrap()).unwrap();
    server.shared_desired = Some(shared);
    if server.service_epoch.is_none() {
        server.service_epoch = Some(
            super::super::service_recovery::synthetic_bootstrap(&server.store, &directory, 100)
                .unwrap(),
        );
    }
    // Running group: dirty boot Store, covered by the epoch like the live path.
    server.persist(None, true).unwrap();
    server.quiesce_groups = server.shared_quiesce_generations();
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], true);
    let (stream, _requester) = UnixStream::pair().unwrap();
    server.quiesce = Some(Quiesce {
        id: 1,
        stream,
        saved: Some(saved.clone()),
        from_revision: server.revision,
    });
    saved
}

/// Wire receipts the actual group root sends while retiring after stop.
#[cfg(target_os = "linux")]
fn send_clean_root_receipts(fixture: &mut RuntimeFixture) -> u64 {
    let root = fixture.group.as_ref().unwrap().worker.ticket.request;
    send(
        &mut fixture.peer,
        &json!({"event":"shared-source-retired","request":root,"clean":true}),
    )
    .unwrap();
    send(
        &mut fixture.peer,
        &json!({"event":"retired","request":root,"clean":true,"ok":true,"error":null}),
    )
    .unwrap();
    root
}

#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_quiesce_clean_group_saves_inactive_store_and_restarts_without_recovery() {
    let mut fixture = RuntimeFixture::new();
    let output = fixture.group.as_ref().unwrap().owner.output.clone();
    let root = send_clean_root_receipts(&mut fixture);
    let saved = accept_shared_quiesce(&mut fixture);
    // Injected kernel-scope receipt: the CPU fixture has no delegated scope.
    fixture.base.server.observe_group_scope(
        &output,
        root,
        json!({"kind":"clean-scope-retired","request":root,"output":output,
            "scope":{"epoch":"synthetic"},"clean_receipt":true,
            "root_exit":{"kind":"exit-code","code":0}}),
    );
    let began = Instant::now();
    fixture
        .base
        .server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    assert!(began.elapsed() < SHUTDOWN_GRACE, "{:?}", began.elapsed());
    let server = &fixture.base.server;
    assert!(server.groups.is_empty());
    let history = server.group_history();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0]["completion"], "clean-retirement");
    assert_eq!(
        history[0]["process_exit"],
        json!({"kind":"exit-code","code":0})
    );
    let actual: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(actual["runtime_active"], false);
    assert_eq!(actual["revision"], saved["revision"].as_u64().unwrap() + 1);
    assert_eq!(server.revision, saved["revision"].as_u64().unwrap() + 1);
    for key in ["desired", "enabled", "confirmed", "failures"] {
        assert_eq!(actual[key], saved[key], "{key} preserved");
    }
    // The next service start sees a clean Store: ordinary start, no recovery.
    let restart =
        super::super::service_recovery::synthetic_bootstrap(&server.store, &server.directory, 101)
            .unwrap();
    assert!(!restart.recovered_previous());
    assert_eq!(restart.status()["automatic_supported"], true);
}

/// Review K7-1: the plan holds no group any more (its last member moved to a
/// separate process, or it was refused after prepare) while its root still
/// retires when the quiesce comes. The quiesce is still a Shared one, decided
/// by the runtime: the certificate needs the root's genuine terminal
/// receipts and held-scope retirement, and without them the dirty Store
/// stays. Before, the plan alone decided and the certificate came without
/// any proof (fail-open).
#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_with_the_group_gone_from_the_plan_still_needs_the_root_retirement() {
    let mut fixture = RuntimeFixture::new();
    send_clean_root_receipts(&mut fixture);
    let saved = accept_shared_quiesce(&mut fixture);
    let server = &mut fixture.base.server;
    server.shared_desired = None;
    let error = server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap_err();
    assert!(format!("{error:#}").contains("lacks genuine"), "{error:#}");
    let actual: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(actual, saved, "uncertified quiesce keeps the dirty Store");
}

/// Review K7-1, the clean side: the root of a group gone from the plan
/// retires with its receipts and its held scope proven; the certificate
/// follows that terminal proof even after the group leaves the plan.
#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_with_the_group_gone_from_the_plan_certifies_after_the_root_retired() {
    let mut fixture = RuntimeFixture::new();
    let output = fixture.group.as_ref().unwrap().owner.output.clone();
    let root = send_clean_root_receipts(&mut fixture);
    let saved = accept_shared_quiesce(&mut fixture);
    let server = &mut fixture.base.server;
    server.shared_desired = None;
    server.observe_group_scope(
        &output,
        root,
        json!({"kind":"clean-scope-retired","request":root,"output":output,
            "scope":{"epoch":"synthetic"},"clean_receipt":true,
            "root_exit":{"kind":"exit-code","code":0}}),
    );
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    assert!(server.groups.is_empty());
    assert_eq!(server.group_history()[0]["completion"], "clean-retirement");
    assert!(
        server.shared_quiesce(),
        "quiesce still tracks the retiring Shared generation"
    );
    let actual: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(actual["runtime_active"], false);
    assert_eq!(actual["revision"], saved["revision"].as_u64().unwrap() + 1);
}

/// In the live journal on 2026-11-23 at 14:29–14:37, queued root status
/// reports refused Shared ExecStop even though the root retired cleanly.
#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_quiesce_reads_root_status_reports_and_certifies() {
    let mut fixture = RuntimeFixture::new();
    let group = fixture.group.as_ref().unwrap();
    let output = group.owner.output.clone();
    let ticket = group.worker.ticket;
    let interval_ns = 16_666_667;
    let message = Message::Member {
        address: group.members[0].expected.address.clone(),
        event: MemberEvent::FrameInterval { interval_ns },
    };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    let stats = wlr_platform::FrameStats {
        fps_tenths: 599,
        discarded_tenths: None,
        source: wlr_platform::FrameSource::Commit,
    };
    let frame_stats = Message::Member {
        address: group.members[0].expected.address.clone(),
        event: MemberEvent::FrameStats(stats),
    };
    let frame_stats: Value = serde_json::from_slice(&frame_stats.encode().unwrap()).unwrap();
    for event in [
        json!({"event":"audio-analysis","request":ticket.request,"state":"active"}),
        json!({"event":"playback-rate","request":ticket.request,"rate":150}),
        json!({"event":"shared-member","request":ticket.request,"connection":ticket.connection,
            "message":message}),
        json!({"event":"shared-member","request":ticket.request,"connection":ticket.connection,
             "message":frame_stats}),
    ] {
        send(&mut fixture.peer, &event).unwrap();
    }

    fixture.refresh_shared_quiesce().unwrap();
    let group = fixture.group.as_ref().unwrap();
    assert_eq!(
        group.worker.analysis,
        Some(wlr_control::protocol::AnalysisState::Active)
    );
    assert_eq!(
        group.worker.applied_rate,
        wlr_control::protocol::PlaybackRate::from_hundredths(150)
    );
    assert_eq!(
        group.members[0].applied_interval,
        Some(Duration::from_nanos(interval_ns))
    );
    assert_eq!(group.members[0].frame_stats, Some(stats));
    let mut byte = [0];
    assert_eq!(
        rustix::net::recv(
            &group.worker.stream,
            &mut byte,
            rustix::net::RecvFlags::PEEK | rustix::net::RecvFlags::DONTWAIT,
        ),
        Err(rustix::io::Errno::AGAIN)
    );

    let root = send_clean_root_receipts(&mut fixture);
    let saved = accept_shared_quiesce(&mut fixture);
    let server = &mut fixture.base.server;
    server.observe_group_scope(
        &output,
        root,
        json!({"kind":"clean-scope-retired","request":root,"output":output,
            "scope":{"epoch":"synthetic"},"clean_receipt":true,
            "root_exit":{"kind":"exit-code","code":0}}),
    );
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    let actual: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(actual["runtime_active"], false);
    assert_eq!(actual["revision"], saved["revision"].as_u64().unwrap() + 1);
}

// не запускался
#[test]
fn shared_execstop_quiesce_consumes_only_current_audio_permitted_ack() {
    let mut fixture = RuntimeFixture::new();
    let group = fixture.group.as_mut().unwrap();
    group.worker.stage = Stage::Active;
    group.audio_permitted = true;
    let request = group.worker.ticket.request;
    let sequence = group.worker.sequence;
    let ack = json!({"event":"audio-permitted","request":request,"sequence":sequence});
    send(&mut fixture.peer, &ack).unwrap();
    fixture.refresh_shared_quiesce().unwrap();
    let worker = &mut fixture.group.as_mut().unwrap().worker;
    assert!(worker.events().unwrap().is_empty());

    let stale = json!({"event":"audio-permitted","request":request,"sequence":sequence + 1});
    send(&mut fixture.peer, &stale).unwrap();
    let error = fixture.refresh_shared_quiesce().unwrap_err();
    assert_eq!(
        error.to_string(),
        "Shared worker changed before ExecStop quiesce acceptance"
    );
    assert_eq!(
        fixture.group.as_mut().unwrap().worker.events().unwrap(),
        vec![stale]
    );
}

// не запускался
#[test]
fn shared_execstop_quiesce_leaves_top_level_frame_interval_unread() {
    let mut fixture = RuntimeFixture::new();
    let request = fixture.group.as_ref().unwrap().worker.ticket.request;
    let interval = json!({"event":"frame-interval","request":request,"interval_ns":16_666_667});
    send(&mut fixture.peer, &interval).unwrap();
    let error = fixture.refresh_shared_quiesce().unwrap_err();
    assert_eq!(
        error.to_string(),
        "Shared worker changed before ExecStop quiesce acceptance"
    );
    assert_eq!(
        fixture.group.as_mut().unwrap().worker.events().unwrap(),
        vec![interval]
    );
}

// не запускался
#[test]
fn shared_execstop_quiesce_leaves_foreign_member_report_and_following_status_unread() {
    let mut fixture = RuntimeFixture::new();
    let group = fixture.group.as_ref().unwrap();
    let request = group.worker.ticket.request;
    let mut address = group.members[0].expected.address.clone();
    address.output = "foreign".into();
    let message = Message::Member {
        address,
        event: MemberEvent::FrameInterval {
            interval_ns: 16_666_667,
        },
    };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    let foreign = json!({"event":"shared-member","request":request,"message":message});
    let analysis = json!({"event":"audio-analysis","request":request,"state":"active"});
    send(&mut fixture.peer, &foreign).unwrap();
    send(&mut fixture.peer, &analysis).unwrap();

    let error = fixture.refresh_shared_quiesce().unwrap_err();
    assert_eq!(
        error.to_string(),
        "Shared worker changed before ExecStop quiesce acceptance"
    );
    let group = fixture.group.as_mut().unwrap();
    assert!(group.error.is_none());
    assert_eq!(group.worker.events().unwrap(), vec![foreign, analysis]);
}

// не запускался
#[test]
fn shared_execstop_quiesce_group_handler_failure_leaves_following_status_unread() {
    let mut fixture = RuntimeFixture::new();
    let request = fixture.group.as_ref().unwrap().worker.ticket.request;
    let bad_rate = json!({"event":"playback-rate","request":request,"rate":0});
    let analysis = json!({"event":"audio-analysis","request":request,"state":"active"});
    send(&mut fixture.peer, &bad_rate).unwrap();
    send(&mut fixture.peer, &analysis).unwrap();

    assert!(fixture.refresh_shared_quiesce().is_err());
    let group = fixture.group.as_mut().unwrap();
    assert!(group.error.is_some());
    assert_eq!(group.worker.events().unwrap(), vec![analysis]);
}

// не запускался
#[test]
fn shared_execstop_quiesce_refuses_buffered_newline_before_reading_socket() {
    use std::io::Write as _;

    let mut fixture = RuntimeFixture::new();
    let worker = &mut fixture.group.as_mut().unwrap().worker;
    let request = worker.ticket.request;
    let mut buffered =
        serde_json::to_vec(&json!({"event":"audio-analysis","request":request,"state":"active"}))
            .unwrap();
    buffered.extend_from_slice(b"\n{");
    worker.input = buffered.clone();
    const SUFFIX: &[u8] = b"\"event\":\"retired\"}\n";
    fixture.peer.write_all(SUFFIX).unwrap();

    let error = fixture.refresh_shared_quiesce().unwrap_err();
    assert_eq!(
        error.to_string(),
        "Shared worker changed before ExecStop quiesce acceptance"
    );
    let worker = &fixture.group.as_ref().unwrap().worker;
    assert_eq!(worker.input, buffered);
    let mut unread = [0; SUFFIX.len()];
    (&worker.stream).read_exact(&mut unread).unwrap();
    assert_eq!(unread.as_slice(), SUFFIX);
}

#[test]
fn shared_execstop_quiesce_refuses_a_real_root_change_and_leaves_it_for_poll() {
    let mut fixture = RuntimeFixture::new();
    let group = fixture.group.as_ref().unwrap();
    let ticket = group.worker.ticket;
    let message = Message::Member {
        address: group.members[0].expected.address.clone(),
        event: MemberEvent::MemberFailed("output gone".into()),
    };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    let failure = json!({"event":"shared-member","request":ticket.request,
        "connection":ticket.connection,"message":message});
    send(
        &mut fixture.peer,
        &json!({"event":"audio-analysis","request":ticket.request,"state":"active"}),
    )
    .unwrap();
    send(&mut fixture.peer, &failure).unwrap();
    let error = fixture.refresh_shared_quiesce().unwrap_err();
    assert_eq!(
        error.to_string(),
        "Shared worker changed before ExecStop quiesce acceptance"
    );
    let worker = &mut fixture.group.as_mut().unwrap().worker;
    assert_eq!(
        worker.analysis,
        Some(wlr_control::protocol::AnalysisState::Active)
    );
    assert_eq!(worker.events().unwrap(), vec![failure]);

    let mut retiring = RuntimeFixture::new();
    let root = retiring.group.as_ref().unwrap().worker.ticket.request;
    let receipt = json!({"event":"retired","request":root,"clean":true,"ok":true,"error":null});
    send(&mut retiring.peer, &receipt).unwrap();
    let error = retiring.refresh_shared_quiesce().unwrap_err();
    assert_eq!(
        error.to_string(),
        "Shared worker changed before ExecStop quiesce acceptance"
    );
    let worker = &mut retiring.group.as_mut().unwrap().worker;
    assert_eq!(worker.events().unwrap(), vec![receipt]);
}

#[test]
fn shared_execstop_quiesce_refuses_eof_after_a_buffered_status_report() {
    use std::io::Write as _;
    use std::net::Shutdown;

    let mut fixture = RuntimeFixture::new();
    let worker = &mut fixture.group.as_mut().unwrap().worker;
    let root = worker.ticket.request;
    let mut line =
        serde_json::to_vec(&json!({"event":"audio-analysis","request":root,"state":"active"}))
            .unwrap();
    line.push(b'\n');
    let (prefix, suffix) = line.split_at(line.len() / 2);
    fixture.peer.write_all(prefix).unwrap();
    assert!(worker.events().unwrap().is_empty());
    assert_eq!(worker.input, prefix);
    fixture.peer.write_all(suffix).unwrap();
    fixture.peer.shutdown(Shutdown::Write).unwrap();

    let error = fixture.refresh_shared_quiesce().unwrap_err();
    assert_eq!(
        error.to_string(),
        "Shared worker changed before ExecStop quiesce acceptance"
    );
    let worker = &mut fixture.group.as_mut().unwrap().worker;
    assert_eq!(
        worker.analysis,
        Some(wlr_control::protocol::AnalysisState::Active)
    );
    assert!(worker.input.is_empty());
    assert!(worker.events().unwrap().is_empty());
    assert!(worker.closed);
}

/// The bootstrap of a Shared group root as `spawn_group` builds it before
/// its containment.
#[cfg(target_os = "linux")]
fn group_root_bootstrap(server: &Server) -> Value {
    let shared = server
        .shared_desired
        .as_ref()
        .unwrap()
        .group_only("desk")
        .unwrap();
    json!({"config":serde_json::from_slice::<Value>(&shared.encode().unwrap()).unwrap(),
        "shared_group":"desk"})
}

/// Live bug (decision `shared/epoch-covers-video`): a Video group under the service epoch ended its
/// coverage at launch (`unsupported-backend-or-shared`), so the Shared
/// ExecStop was refused ("service attestation unavailable", ExecStop status 1,
/// unit `failed`) although the group retired clean. Now the Video root is
/// admitted as contained Video: coverage stays, the ExecStop gate passes,
/// quiesce certifies the clean stop and the next start keeps the intent.
#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_video_group_keeps_coverage_and_quiesces_clean() {
    let mut fixture = RuntimeFixture::video();
    let output = fixture.group.as_ref().unwrap().owner.output.clone();
    let owner = fixture.group.as_ref().unwrap().owner.clone();
    let root = send_clean_root_receipts(&mut fixture);
    let saved = accept_shared_quiesce(&mut fixture);
    let server = &mut fixture.base.server;
    let bootstrap = group_root_bootstrap(server);
    let admission = server
        .admit_service_launch(&owner, &bootstrap, true)
        .unwrap();
    assert_eq!(
        super::super::containment_of(super::super::owned_scope::Hold::Root, admission).unwrap(),
        crate::manager::Containment::native(
            true,
            Some(crate::manager::containment::NativeKind::Video)
        )
        .unwrap()
    );
    let epoch = server.service_epoch.as_ref().unwrap();
    assert_eq!(epoch.status()["automatic_supported"], true);
    epoch
        .execstop_coverage()
        .expect("a Video group keeps the Shared ExecStop attestation");
    server.observe_group_scope(
        &output,
        root,
        json!({"kind":"clean-scope-retired","request":root,"output":output,
            "scope":{"epoch":"synthetic"},"clean_receipt":true,
            "root_exit":{"kind":"exit-code","code":0}}),
    );
    // The certificate the ExecStop client turns into exit 0.
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    assert!(server.groups.is_empty());
    assert_eq!(server.group_history()[0]["completion"], "clean-retirement");
    let actual: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(actual["runtime_active"], false);
    assert_eq!(actual["revision"], saved["revision"].as_u64().unwrap() + 1);
    for key in ["desired", "enabled", "confirmed", "failures"] {
        assert_eq!(actual[key], saved[key], "{key} preserved");
    }
    let restart =
        super::super::service_recovery::synthetic_bootstrap(&server.store, &server.directory, 101)
            .unwrap();
    assert!(!restart.recovered_previous());
    assert_eq!(restart.status()["automatic_supported"], true);
    // The next start brings the same intent back: the whole group, ordinary.
    assert!(matches!(
        super::super::service_recovery::saved_intent_decision(Some(&actual), &saved["desired"]),
        super::super::service_recovery::StartupApply::Ordinary
    ));
}

/// What the epoch cannot cover still refuses the Shared ExecStop, now with a
/// code: a group root without its held generation scope.
#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_uncontained_group_launch_refuses_with_a_code() {
    let mut fixture = RuntimeFixture::video();
    let owner = fixture.group.as_ref().unwrap().owner.clone();
    accept_shared_quiesce(&mut fixture);
    let server = &mut fixture.base.server;
    let bootstrap = group_root_bootstrap(server);
    let admission = server
        .admit_service_launch(&owner, &bootstrap, false)
        .unwrap();
    assert_eq!(
        super::super::containment_of(super::super::owned_scope::Hold::None, admission).unwrap(),
        crate::manager::Containment::Open
    );
    let epoch = server.service_epoch.as_ref().unwrap();
    let status = epoch.status();
    assert_eq!(status["automatic_supported"], false);
    assert_eq!(status["coverage"], "unsupported-uncontained-launch");
    assert!(status["unsupported_reason"].as_str().is_some());
    let refusal = format!("{:#}", epoch.execstop_coverage().unwrap_err());
    assert!(
        refusal.starts_with(
            "Shared ExecStop service attestation unavailable: unsupported-uncontained-launch: "
        ),
        "{refusal}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_quiesce_without_scope_receipt_is_not_certified() {
    let mut fixture = RuntimeFixture::new();
    send_clean_root_receipts(&mut fixture);
    let saved = accept_shared_quiesce(&mut fixture);
    // Clean wire receipts alone never certify: no held-scope retirement fact.
    let error = fixture
        .base
        .server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap_err();
    assert!(format!("{error:#}").contains("lacks genuine"), "{error:#}");
    let actual: Value =
        serde_json::from_slice(&fixture.base.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(actual, saved, "uncertified quiesce keeps the dirty Store");
}

#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_quiesce_hung_group_root_is_killed_within_bound() {
    use std::os::unix::process::ExitStatusExt;
    let mut fixture = RuntimeFixture::with_root(true);
    let saved = accept_shared_quiesce(&mut fixture);
    drop(take_journal());
    let began = Instant::now();
    let error = fixture
        .base
        .server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap_err()
        .to_string();
    let elapsed = began.elapsed();
    assert!(elapsed >= SHUTDOWN_GRACE, "{elapsed:?}");
    assert_escalated_stop_within_its_limits(&take_stop_phases(), Duration::ZERO);
    assert!(error.contains("forced manager exit"), "{error}");
    assert!(
        error.contains("all owned processes reaped: true"),
        "{error}"
    );
    let group = &fixture.base.server.groups["desk"];
    assert_eq!(
        group.worker.exit.expect("killed root reaped").signal(),
        Some(rustix::process::Signal::KILL.as_raw())
    );
    // Unconfirmed cleanup keeps the marker: the next start takes recovery.
    let actual: Value =
        serde_json::from_slice(&fixture.base.server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(actual["runtime_active"], true);
    assert_eq!(actual["desired"], saved["desired"]);
}

#[cfg(target_os = "linux")]
fn fill_root_socket(id: &str, group: &GroupWorker) {
    use std::io::{ErrorKind, Write};

    let mut stream = &group.worker.stream;
    let mut chunk = &[0; 4096][..];
    loop {
        match stream.write(chunk) {
            Ok(count) => assert!(count > 0, "{id} socket closed"),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                if chunk.len() == 1 {
                    break;
                }
                chunk = &chunk[..1];
            }
            Err(error) => panic!("filling {id} socket: {error}"),
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_quiesce_three_hung_roots_with_full_sockets_are_killed_within_bound() {
    use std::os::unix::process::ExitStatusExt;

    let mut fixture = RuntimeFixture::with_root(true);
    let template = fixture.base.server.desired["A"].clone();
    // The fixture already holds the desk peer. Keep the other two open too.
    let mut peers = Vec::new();
    for (id, outputs) in [("side", ["C", "D"]), ("wall", ["E", "F"])] {
        let members = outputs.map(|output| Assignment {
            output: output.into(),
            ..template.clone()
        });
        fixture.base.server.desired.extend(
            members
                .iter()
                .map(|member| (member.output.clone(), member.clone())),
        );
        let specification = GroupSpecification {
            id: id.into(),
            members: Vec::from(members),
        };
        let (group, peer) = RuntimeFixture::build_group(
            &mut fixture.base,
            specification,
            super::super::tests::Fixture::hung_worker,
        );
        fixture.base.server.groups.insert(id.into(), group);
        peers.push(peer);
    }
    accept_shared_quiesce(&mut fixture);
    let server = &mut fixture.base.server;
    assert_eq!(server.groups.len(), 3);
    for (id, group) in &server.groups {
        fill_root_socket(id, group);
    }

    drop(take_journal());
    let began = Instant::now();
    let error = server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap_err()
        .to_string();
    let elapsed = began.elapsed();
    drop(peers);
    assert!(elapsed >= SHUTDOWN_GRACE, "{elapsed:?}");
    assert_escalated_stop_within_its_limits(&take_stop_phases(), Duration::ZERO);
    assert!(error.contains("forced manager exit"), "{error}");
    assert!(
        error.contains("all owned processes reaped: true"),
        "{error}"
    );
    for id in ["desk", "side", "wall"] {
        let worker = &server.groups[id].worker;
        assert_eq!(
            worker.exit.and_then(|exit| exit.signal()),
            Some(rustix::process::Signal::KILL.as_raw()),
            "{id} root must be killed and reaped"
        );
        assert_eq!(
            worker.stop_error.as_deref(),
            Some("manager write deadline elapsed"),
            "{id} root must get an IPC stop attempt"
        );
    }
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], true, "no quiescence certificate");
}

#[cfg(target_os = "linux")]
thread_local! {
    static REPEAT_STOP_ON_ROOT_WRITE: RefCell<Option<wlr_platform::StopToken>> = const { RefCell::new(None) };
}

#[cfg(target_os = "linux")]
pub(super) fn observe_root_stop_write(worker: &Worker) {
    if let Some(urgent) = REPEAT_STOP_ON_ROOT_WRITE.with(|slot| slot.borrow_mut().take()) {
        journal(&format!("shutdown Shared IPC write to {}", worker.output));
        urgent.stop();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn full_shared_socket_cannot_delay_single_or_urgent_stop() {
    use std::os::unix::process::ExitStatusExt;

    let mut fixture = RuntimeFixture::with_root(true);
    let assignment = fixture.base.scene_assignment("C");
    let (mut single, _single_peer) = fixture.base.hung_worker("C");
    let server = &mut fixture.base.server;
    single.ticket = server
        .state
        .begin(assignment.clone(), Instant::now())
        .unwrap();
    let output = server.state.outputs.get_mut("C").unwrap();
    output.confirmed = output.pending.take().map(|pending| pending.assignment);
    output.running = true;
    server.desired.insert("C".into(), assignment);
    server.active.insert("C".into(), single);
    accept_shared_quiesce(&mut fixture);

    let server = &mut fixture.base.server;
    // The peer is held in the fixture and never reads, so every stop write
    // would block until the connection is closed.
    fill_root_socket("desk", &server.groups["desk"]);
    drop(take_journal());
    let urgent = wlr_platform::StopToken::default();
    REPEAT_STOP_ON_ROOT_WRITE.with(|slot| *slot.borrow_mut() = Some(urgent.clone()));
    let began = Instant::now();
    let error = server.terminate(None, &urgent).unwrap_err().to_string();
    let elapsed = began.elapsed();
    let journal = take_journal();
    let operations: Vec<_> = journal
        .iter()
        .filter(|line| line.starts_with("shutdown "))
        .map(String::as_str)
        .collect();
    assert_eq!(
        operations,
        [
            "shutdown sent SIGTERM to C",
            "shutdown Shared IPC write to @shared:desk"
        ]
    );
    assert!(error.contains("repeated termination signal"), "{error}");
    assert!(error.contains("forced manager exit"), "{error}");
    let root = &server.groups["desk"].worker;
    assert_eq!(root.stop_error, None, "IPC did not wait for its deadline");
    assert!(elapsed < SHUTDOWN_GRACE, "{elapsed:?}");
    for worker in [root, &server.active["C"]] {
        assert_eq!(
            worker.exit.and_then(|exit| exit.signal()),
            Some(rustix::process::Signal::KILL.as_raw()),
            "{} must be killed and reaped",
            worker.output
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_quiesce_repeated_signal_escalates_hung_group_root_at_once() {
    let mut fixture = RuntimeFixture::with_root(true);
    accept_shared_quiesce(&mut fixture);
    let urgent = wlr_platform::StopToken::default();
    urgent.stop();
    let began = Instant::now();
    let error = fixture
        .base
        .server
        .terminate(None, &urgent)
        .unwrap_err()
        .to_string();
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    assert!(error.contains("repeated termination signal"), "{error}");
    assert!(error.contains("forced manager exit"), "{error}");
}

/// Decision `manager/shared-execstop-certificate`: an enabled member whose output is gone (unplugged monitor)
/// does not block ExecStop acceptance; any member mid-transition does.
#[test]
fn shared_execstop_quiesce_member_readiness_accepts_unbound_waiting_member_only() {
    let mut fixture = RuntimeFixture::new();
    fixture.base.server.enabled = ["A", "B"].map(String::from).into();
    let (server, group) = fixture.parts();
    assert!(group.members[0].stage == MemberStage::Waiting);
    assert!(server.member_quiesce_ready("desk", &group.members[0]));
    group.members[0].deadline = Some(Instant::now());
    assert!(
        !server.member_quiesce_ready("desk", &group.members[0]),
        "pending deadline"
    );
    group.members[0].deadline = None;
    for (name, stage) in [
        ("preparing", MemberStage::Preparing),
        ("prepared", MemberStage::Prepared),
        ("submitted", MemberStage::Submitted),
        ("confirming", MemberStage::Confirming),
        ("detaching", MemberStage::Detaching),
        ("failed", MemberStage::Failed),
    ] {
        group.members[0].stage = stage;
        assert!(
            !server.member_quiesce_ready("desk", &group.members[0]),
            "{name}"
        );
    }
    group.members[0].stage = MemberStage::Waiting;
    server.enabled.remove("A");
    assert!(
        !server.member_quiesce_ready("desk", &group.members[0]),
        "disabled member must be a completed user stop"
    );
    server.enabled.insert("A".into());
    fixture.bind_and_prepare(1);
    let (server, group) = fixture.parts();
    assert!(group.members[1].expected.current.is_some());
    group.members[1].stage = MemberStage::Waiting;
    assert!(
        !server.member_quiesce_ready("desk", &group.members[1]),
        "a bound member is never treated as unplugged"
    );
}

/// Every monitor of a Shared process was unplugged before the service
/// started: the root prepared its source and waits, no member ever showed
/// and its sound was never permitted (decision
/// `manager/quiesce-waits-for-output`).
#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_quiesce_accepts_a_root_that_never_showed() {
    let mut fixture = RuntimeFixture::new();
    fixture.base.server.enabled = ["A", "B"].map(String::from).into();
    let generation = fixture.group.as_ref().unwrap().worker.ticket;
    let owner = fixture.group.as_ref().unwrap().owner.output.clone();
    let root = fixture.base.root.clone();
    fixture
        .base
        .server
        .recovery
        .test_hold_generation(&owner, generation, &root);
    let ready = |fixture: &mut RuntimeFixture| {
        let group = fixture.group.take().unwrap();
        let server = &mut fixture.base.server;
        server.groups.insert("desk".into(), group);
        let ready = server.shared_groups_quiesce_ready() && server.shared_outputs_quiesce_settled();
        fixture.group = server.groups.remove("desk");
        ready
    };
    assert!(ready(&mut fixture), "no monitor at all");

    fixture.group.as_mut().unwrap().profile = false;
    assert!(!ready(&mut fixture), "the root still prepares its source");
    fixture.group.as_mut().unwrap().profile = true;
    fixture.bind_and_prepare(0);
    assert!(
        !ready(&mut fixture),
        "a monitor returned: its member prepares"
    );
}

/// A running member loses its monitor next to a separate process that has
/// not reported yet: the output is gone all the same. The surface of a
/// member that leaves says nothing about the monitor. The member reports the
/// return of its monitor next to that ticket too.
#[test]
fn shared_member_reports_a_lost_monitor_next_to_another_ticket() {
    use crate::manager::Connection;

    for (leaving, main_slot) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut fixture = RuntimeFixture::new();
        fixture.base.server.enabled = ["A", "B"].map(String::from).into();
        fixture.activate_first();
        let (server, group) = fixture.parts();
        let member = &mut group.members[0];
        let address = member.expected.address.clone();
        let next = member.expected.assignment.clone();
        if leaving {
            member.stop_requested = true;
            member.stage = MemberStage::Detaching;
        }
        if main_slot {
            server.state.begin(next, Instant::now()).unwrap();
        } else {
            server.state.begin_candidate(next, Instant::now()).unwrap();
        }
        assert_eq!(server.state.outputs["A"].connection, Connection::Present);
        let event = json!({"event":"shared-member-unbound",
            "request":group.worker.ticket.request,"output":address.output,
            "member_request":address.ticket.request,
            "member_connection":address.ticket.connection});
        server
            .group_event(group, event, WorkerEventBatchPhase::Normal)
            .unwrap();
        let expected = if leaving {
            Connection::Present
        } else {
            Connection::Absent
        };
        assert_eq!(
            server.state.outputs["A"].connection, expected,
            "leaving={leaving} main_slot={main_slot}"
        );
        if leaving {
            continue;
        }
        server
            .group_member_event(
                group,
                Message::Member {
                    address,
                    event: MemberEvent::VisualState {
                        binding: binding(9),
                        sequence: 2,
                    },
                },
            )
            .unwrap();
        assert_eq!(
            server.state.outputs["A"].connection,
            Connection::Present,
            "the monitor is back, main_slot={main_slot}"
        );
    }
}

/// The monitor is unplugged as the service stops: the member's report is
/// still on the socket when ExecStop asks.
#[test]
fn shared_execstop_quiesce_reads_a_member_unplugged_during_the_stop() {
    let mut fixture = RuntimeFixture::new();
    fixture.base.server.enabled = ["A", "B"].map(String::from).into();
    fixture.activate_first();
    let group = fixture.group.as_ref().unwrap();
    let root = group.worker.ticket.request;
    let address = group.members[0].expected.address.clone();
    send(
        &mut fixture.peer,
        &json!({"event":"shared-member-unbound","request":root,"output":address.output,
            "member_request":address.ticket.request,
            "member_connection":address.ticket.connection}),
    )
    .unwrap();
    fixture.refresh_shared_quiesce().unwrap();
    let (server, group) = fixture.parts();
    assert_eq!(group.members[0].stage, MemberStage::Waiting);
    assert!(server.member_quiesce_ready("desk", &group.members[0]));
}

// не запускался
#[test]
fn shared_execstop_quiesce_member_readiness_accepts_cancelled_unbound_stop() {
    let mut fixture = RuntimeFixture::new();
    let (server, group) = fixture.parts();
    let member = &mut group.members[0];
    server.enabled.remove(&member.expected.address.output);
    member.stop_requested = true;
    member.stage = MemberStage::CancelledUnbound;
    assert!(member.expected.current.is_none());
    assert!(member.deadline.is_none());
    assert!(member.visual_receipt.is_none());
    assert!(server.member_quiesce_ready("desk", member));

    member.deadline = Some(Instant::now());
    assert!(!server.member_quiesce_ready("desk", member));
}

/// Decision `manager/pending-missing-monitor-desired` (backlog C14): a member whose monitor is gone keeps a pending
/// transaction with changed intent (new worker paths after an install). That
/// parked desired intent does not block ExecStop; anything in exchange with a
/// worker, a connected output or intent that is not the saved desired does.
#[test]
fn shared_execstop_quiesce_outputs_accept_absent_member_pending_with_changed_intent_only() {
    let mut fixture = RuntimeFixture::new();
    fixture.base.server.enabled = ["A", "B"].map(String::from).into();
    let changed = fixture.change_waiting_member(1, 15);
    {
        let state = &fixture.base.server.state;
        assert_ne!(
            state.outputs["B"]
                .confirmed
                .as_ref()
                .unwrap()
                .value()
                .unwrap(),
            changed.value().unwrap(),
            "confirmed keeps the old assignment"
        );
        assert!(state.outputs["B"].pending.as_ref().unwrap().awaits_output());
    }
    // Member A is still preparing: a transaction in progress always refuses.
    fixture.bind_and_prepare(0);
    assert!(!fixture.outputs_settled(), "preparing member transaction");
    fixture.advance().unwrap();
    let _activate = receive(&mut fixture.peer, 4096).unwrap();
    assert!(!fixture.outputs_settled(), "submitted member transaction");
    fixture.present(0, 0).unwrap();
    fixture.advance().unwrap();
    let _confirm = receive(&mut fixture.peer, 4096).unwrap();
    assert!(!fixture.outputs_settled(), "confirming member transaction");
    fixture.present(0, 1).unwrap();
    fixture.advance().unwrap();
    let _permit = receive(&mut fixture.peer, 4096).unwrap();
    assert!(fixture.base.server.state.outputs["A"].pending.is_none());
    assert!(
        fixture.base.server.state.outputs["B"].pending.is_some(),
        "absent member keeps its changed intent pending"
    );
    assert!(
        fixture.outputs_settled(),
        "parked intent of an absent output"
    );

    // The same pending with the unchanged (confirmed) assignment is accepted too.
    let original = fixture.base.server.state.outputs["B"]
        .confirmed
        .clone()
        .unwrap();
    fixture.change_waiting_member(1, original.fps);
    assert!(fixture.outputs_settled(), "unchanged parked intent");
    fixture.change_waiting_member(1, changed.fps);

    // Pending intent that is not the saved desired is never parked intent.
    let mut other = changed.clone();
    other.fps = 12;
    fixture.base.server.desired.insert("B".into(), other);
    assert!(!fixture.outputs_settled(), "pending differs from desired");
    fixture
        .base
        .server
        .desired
        .insert("B".into(), changed.clone());
    assert!(fixture.outputs_settled());

    // A connected output with a waiting transaction is inconsistent: refuse.
    let output = fixture.base.server.state.outputs.get_mut("B").unwrap();
    output.connection = crate::manager::Connection::Present;
    assert!(!fixture.outputs_settled(), "connected output");
    let output = fixture.base.server.state.outputs.get_mut("B").unwrap();
    output.connection = crate::manager::Connection::Absent;
    assert!(fixture.outputs_settled());

    // Recovery debt, a disabled member and a stop in progress all refuse.
    let output = fixture.base.server.state.outputs.get_mut("B").unwrap();
    output.recovery_required = Some(wlr_control::protocol::Problem::new(
        wlr_control::protocol::ProblemCode::CleanupUnconfirmed,
        "unconfirmed",
    ));
    assert!(
        fixture.outputs_settled(),
        "a name of the state holds no process"
    );
    let output = fixture.base.server.state.outputs.get_mut("B").unwrap();
    output.recovery_required = None;
    fixture.base.server.enabled.remove("B");
    assert!(!fixture.outputs_settled(), "disabled member");
    fixture.base.server.enabled.insert("B".into());
    fixture.group.as_mut().unwrap().members[1].stop_requested = true;
    assert!(!fixture.outputs_settled(), "member stop in progress");
    fixture.group.as_mut().unwrap().members[1].stop_requested = false;
    assert!(fixture.outputs_settled());

    // Pending without the owning group member (no root holds it) refuses.
    let group = fixture.group.take().unwrap();
    assert!(
        !fixture.base.server.shared_outputs_quiesce_settled(),
        "no group owner"
    );
    fixture.group = Some(group);

    // The monitor returns: the member binds and prepares, the transaction runs.
    fixture.bind_and_prepare(1);
    assert!(!fixture.outputs_settled(), "pending on a connected output");
}

/// не запускался: решение «без сборок» 2026-11-23
#[cfg(target_os = "linux")]
#[test]
fn shared_live_cap_keeps_an_absent_member_quiescent_and_commits_on_return() {
    use crate::manager_runtime::group_edit::GroupEntry;
    use wlr_control::protocol::{Applied, Event, TransactionPhase};

    let mut fixture = RuntimeFixture::build(false, ProjectKind::Scene, Some(60));
    let root = fixture.base.root.clone();
    let (server, group) = fixture.parts();
    fs::write(
        group.owner.project.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},"objects":[]}"#,
    )
    .unwrap();
    let generation = group.worker.ticket;
    let member_ticket = group.members[1].expected.address.ticket;
    let enabled = ["A", "B"].map(String::from);
    let mut desired = server.desired_edit();
    desired.groups.push(GroupEntry {
        id: "desk".into(),
        members: enabled.to_vec(),
    });
    server.enabled = enabled.into();
    server.set_desired(&desired).unwrap();
    server.recovery.test_capability(&root);
    server
        .recovery
        .test_hold_generation(&group.owner.output, generation, &root);
    server.state.group_member_unbound("B").unwrap();
    fixture.activate_first();

    let server = &mut fixture.base.server;
    server
        .groups
        .insert("desk".into(), fixture.group.take().unwrap());
    change_members(server, |assignment| {
        if assignment["output"] == "B" {
            assignment["fps"] = json!(30);
        }
    })
    .unwrap();
    let accepted = server.revision;
    let group = &server.groups["desk"];
    assert_eq!(group.worker.ticket, generation);
    assert_eq!(group.members[0].stage, MemberStage::Active);
    assert_eq!(group.members[1].stage, MemberStage::Waiting);
    assert_eq!(group.members[1].expected.assignment.fps, 60);
    let saved = server
        .quiesce_ready(true)
        .expect("absent B must not refuse quiesce");
    assert!(saved.is_some());
    let pending = server.state.outputs["B"].pending.as_ref().unwrap();
    assert!(pending.awaits_output());
    assert_eq!(pending.ticket, member_ticket);
    assert_eq!(pending.assignment.fps, 30);

    fixture.group = server.groups.remove("desk");
    fixture.bind_and_prepare(1);
    fixture.advance().unwrap();
    let _activate = receive(&mut fixture.peer, 4096).unwrap();
    fixture.present(1, 0).unwrap();
    let _confirm = receive(&mut fixture.peer, 4096).unwrap();
    fixture.present(1, 1).unwrap();
    fixture.advance().unwrap();

    let server = &fixture.base.server;
    let output = &server.state.outputs["B"];
    assert!(output.running && output.pending.is_none());
    assert_eq!(output.confirmed.as_ref(), Some(&server.desired["B"]));
    assert_eq!(output.confirmed.as_ref().unwrap().fps, 30);
    assert!(server.events.iter().any(|event| matches!(event,
        Event::Transaction {
            output,
            revision,
            phase: TransactionPhase::Committed,
            applied: Some(Applied::FirstFrame),
            ..
        } if output == "B" && *revision == accepted
    )));
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    let confirmed = Config::parse(&serde_json::to_vec(&saved["confirmed"]).unwrap()).unwrap();
    let saved_member = confirmed
        .assignments
        .iter()
        .find(|a| a.output == "B")
        .unwrap();
    assert_eq!(saved_member.fps, 30);
}

/// Decision `manager/pending-missing-monitor-desired`: ExecStop with an absent member whose intent changed. The
/// certificate still needs genuine root receipts and the clean scope; the
/// Store keeps the new desired assignment with runtime_active=false and the
/// next start is ordinary and begins exactly that assignment.
#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_quiesce_with_changed_absent_member_saves_new_desired_without_recovery() {
    let mut fixture = RuntimeFixture::new();
    fixture.base.server.enabled = ["A", "B"].map(String::from).into();
    let old = fixture.base.server.state.outputs["B"]
        .confirmed
        .clone()
        .unwrap();
    let changed = fixture.change_waiting_member(1, 15);
    // The service epoch exists from the start, as in `serve`: the member
    // commit below already writes a dirty Store under it.
    let server = &mut fixture.base.server;
    server.service_epoch = Some(
        super::super::service_recovery::synthetic_bootstrap(&server.store, &server.directory, 100)
            .unwrap(),
    );
    fixture.activate_first();
    assert!(fixture.outputs_settled());
    let output = fixture.group.as_ref().unwrap().owner.output.clone();
    let root = send_clean_root_receipts(&mut fixture);
    let saved = accept_shared_quiesce(&mut fixture);
    fixture.base.server.observe_group_scope(
        &output,
        root,
        json!({"kind":"clean-scope-retired","request":root,"output":output,
            "scope":{"epoch":"synthetic"},"clean_receipt":true,
            "root_exit":{"kind":"exit-code","code":0}}),
    );
    fixture
        .base
        .server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    let server = &fixture.base.server;
    assert!(server.groups.is_empty());
    assert!(
        server
            .state
            .outputs
            .values()
            .all(|output| output.pending.is_none() && output.recovery_required.is_none()),
        "retirement consumed the parked transaction"
    );
    let actual: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(actual["runtime_active"], false);
    assert_eq!(actual["revision"], saved["revision"].as_u64().unwrap() + 1);
    for key in ["desired", "enabled", "confirmed", "failures"] {
        assert_eq!(actual[key], saved[key], "{key} preserved");
    }
    let desired_b = actual["desired"]["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|assignment| assignment["output"] == "B")
        .unwrap();
    assert_eq!(desired_b["fps"], changed.fps, "new intent saved as desired");
    let confirmed_b = actual["confirmed"]["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|assignment| assignment["output"] == "B")
        .unwrap();
    assert_eq!(
        confirmed_b["fps"], old.fps,
        "never presented: not confirmed"
    );

    let restart =
        super::super::service_recovery::synthetic_bootstrap(&server.store, &server.directory, 101)
            .unwrap();
    assert!(!restart.recovered_previous());
    assert_eq!(restart.status()["automatic_supported"], true);
    // The next manager restores the clean Store without recovery debt; its
    // group specification (what the start begins per member) carries the
    // new assignment for the returning monitor.
    let directory = server.directory.clone();
    let spare = fixture.base.root.join("spare");
    let placeholder = Server::restore(Store::open(&spare).unwrap(), &spare, false).unwrap();
    drop(std::mem::replace(&mut fixture.base.server, placeholder));
    let mut next = Server::restore(Store::reopen(&directory).unwrap(), &directory, false).unwrap();
    next.memory_roots = memory_roots(&fixture.base.root);
    assert!(!next.unclean_owner);
    assert!(
        next.state
            .outputs
            .values()
            .all(|output| output.recovery_required.is_none() && output.pending.is_none())
    );
    // Saved desired has no groups (the plan puts B with A again).
    assert_eq!(next.desired["B"].value().unwrap(), changed.value().unwrap());
    assert_eq!(
        next.state.outputs["B"]
            .confirmed
            .as_ref()
            .unwrap()
            .value()
            .unwrap(),
        old.value().unwrap()
    );
    fixture.base.server = next;
}

/// An output that needs `recover` next to a running Shared process: its
/// processes are gone, its restart waits or is over, and the manager keeps a
/// diagnostic. None of that refuses the ExecStop, and the next manager still
/// has the intent, the reason and the requirement (decision
/// `manager/quiesce-refuses-by-fact`).
#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_quiesce_next_to_an_output_that_requires_recovery() {
    use wlr_control::protocol::{Problem, ProblemCode};

    let mut fixture = RuntimeFixture::new();
    let c = fixture.base.scene_assignment("C");
    let server = &mut fixture.base.server;
    server.enabled = ["A", "B", "C"].map(String::from).into();
    server.desired.insert("C".into(), c.clone());
    server
        .state
        .outputs
        .entry("C".into())
        .or_default()
        .confirmed = Some(c.clone());
    server.service_epoch = Some(
        super::super::service_recovery::synthetic_bootstrap(&server.store, &server.directory, 100)
            .unwrap(),
    );
    fixture.activate_first();
    let server = &mut fixture.base.server;
    server
        .state
        .cleanup_refused(
            "C",
            ProblemCode::RestartExhausted,
            "five failures in a row; run recover",
        )
        .unwrap();
    server.recovery.test_retired("D", Instant::now());
    assert!(server.recovery.retry_pending("D"));
    server.launches.insert(Launch::Output("C".into()));
    server.last_error = Some(Problem::new(ProblemCode::RestoreFailed, "C did not start"));
    server.persist(None, true).unwrap();

    let output = fixture.group.as_ref().unwrap().owner.output.clone();
    let root = send_clean_root_receipts(&mut fixture);
    let saved = accept_shared_quiesce(&mut fixture);
    let server = &mut fixture.base.server;
    server.observe_group_scope(
        &output,
        root,
        json!({"kind":"clean-scope-retired","request":root,"output":output,
            "scope":{"epoch":"synthetic"},"clean_receipt":true,
            "root_exit":{"kind":"exit-code","code":0}}),
    );
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    let actual: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(actual["runtime_active"], false);
    for key in ["desired", "enabled", "confirmed"] {
        assert_eq!(actual[key], saved[key], "{key} preserved");
    }

    let directory = server.directory.clone();
    let spare = fixture.base.root.join("spare");
    let placeholder = Server::restore(Store::open(&spare).unwrap(), &spare, false).unwrap();
    drop(std::mem::replace(&mut fixture.base.server, placeholder));
    let next = Server::restore(Store::reopen(&directory).unwrap(), &directory, false).unwrap();
    assert!(!next.unclean_owner);
    assert_eq!(next.desired["C"], c);
    let required = next.state.outputs["C"].recovery_required.as_ref().unwrap();
    assert_eq!(required.code, ProblemCode::RestartExhausted);
    assert_eq!(
        required.message.as_deref(),
        Some("five failures in a row; run recover")
    );
    assert!(next.state.outputs["A"].recovery_required.is_none());
    fixture.base.server = next;
}

/// The manager loop sleeps until the earliest member gate; a member that
/// loses its output mid-preparation drops its gate with the stage, so it
/// neither wakes the loop nor times out as a presentation failure later.
#[test]
fn shared_runtime_unbound_member_drops_gate_deadline_and_loop_sees_earliest_gate() {
    let mut fixture = RuntimeFixture::new();
    fixture.base.server.enabled = ["A", "B"].map(String::from).into();
    assert_eq!(fixture.base.server.group_member_deadline(), None);
    fixture.bind_and_prepare(0);
    fixture.bind_and_prepare(1);
    let early = Instant::now() + Duration::from_secs(5);
    fixture.group.as_mut().unwrap().members[1].deadline = Some(early);
    let group = fixture.group.take().unwrap();
    fixture.base.server.groups.insert("desk".into(), group);
    assert_eq!(fixture.base.server.group_member_deadline(), Some(early));
    fixture.group = fixture.base.server.groups.remove("desk");

    let group = fixture.group.as_ref().unwrap();
    let root = group.worker.ticket.request;
    let address = group.members[1].expected.address.clone();
    send(
        &mut fixture.peer,
        &json!({"event":"shared-member-unbound","request":root,"output":address.output,
            "member_request":address.ticket.request,
            "member_connection":address.ticket.connection}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.group.as_ref().unwrap().members[1].stage != MemberStage::Waiting {
        assert!(Instant::now() < deadline, "unbound event not observed");
        fixture.advance().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    let member = &fixture.group.as_ref().unwrap().members[1];
    assert_eq!(member.deadline, None, "Waiting carries no gate");
    assert!(member.expected.current.is_none());
    let (server, group) = fixture.parts();
    assert!(server.member_quiesce_ready("desk", &group.members[1]));
    let remaining = group.members[0].deadline.expect("member A still preparing");
    let group = fixture.group.take().unwrap();
    fixture.base.server.groups.insert("desk".into(), group);
    assert_eq!(
        fixture.base.server.group_member_deadline(),
        Some(remaining),
        "only the still-gated member wakes the loop"
    );
    fixture.group = fixture.base.server.groups.remove("desk");
}

// Bounded automatic restart of a crashed Shared group (decisions `groups/shared-process-failure-group-error`, `groups/unified-restart-backoff-policy`, `groups/first-frame-failure-blocks-recovery`, `groups/user-stop-cancels-recovery`, `groups/recover-shared-whole-group`, `groups/start-apply-allowed-on-last-error`, `groups/status-restart-field-v1`).
// The kernel facts (scope extinction, delegated capability) are synthetic CPU
// inputs; the production consumers of those facts run unchanged.

#[cfg(target_os = "linux")]
const RESTART_KEY: &str = "@shared:desk";

/// A running Shared group "desk" (A, B) with saved V2 intent and a held
/// stand-in generation under the current intent.
#[cfg(target_os = "linux")]
fn restart_fixture() -> RuntimeFixture {
    restart_fixture_with(RuntimeFixture::new())
}

#[cfg(target_os = "linux")]
fn restart_fixture_with(mut fixture: RuntimeFixture) -> RuntimeFixture {
    use crate::manager_runtime::group_edit::GroupEntry;

    let root = fixture.base.root.clone();
    let server = &mut fixture.base.server;
    let mut desired = server.desired_edit();
    // Seed the plan of the existing process. Persist only the output intent.
    desired.groups.push(GroupEntry {
        id: "desk".into(),
        members: vec!["A".into(), "B".into()],
    });
    server.set_desired(&desired).unwrap();
    server.enabled = ["A", "B"].map(String::from).into();
    server.recovery.change_intent(RESTART_KEY).unwrap();
    server.persist(None, true).unwrap();
    let group = fixture.group.as_mut().unwrap();
    group.worker.stage = Stage::Active;
    group.audio_permitted = true;
    server
        .recovery
        .test_hold_generation(RESTART_KEY, group.worker.ticket, &root);
    fixture
}

/// A fresh restart with its live root but no member frames yet.
#[cfg(target_os = "linux")]
fn restarting_group(
    fixture: &mut RuntimeFixture,
    specification: &GroupSpecification,
    owner: &Assignment,
) -> GroupWorker {
    let root = fixture.base.root.clone();
    let ticket = fixture.base.server.state.reserve_group_root().unwrap();
    let generation = GroupGeneration::new(ticket.request).unwrap();
    let members = specification
        .members
        .iter()
        .map(|assignment| {
            let assignment = assignment.clone();
            let ticket = fixture
                .base
                .server
                .state
                .begin(assignment.clone(), Instant::now())
                .unwrap();
            GroupMember {
                expected: ExpectedMember {
                    address: MemberAddress {
                        group: generation,
                        output: assignment.output.clone(),
                        ticket,
                    },
                    assignment,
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
                applied_interval: None,
                frame_stats: None,
            }
        })
        .collect();
    let (mut worker, peer) = fixture.base.cpu_worker(&owner.output);
    // The peer end stays open like a live control channel.
    fixture.peer = peer;
    worker.ticket = ticket;
    worker.stage = Stage::Prepared;
    fixture
        .base
        .server
        .recovery
        .test_hold_generation(&owner.output, ticket, &root);
    GroupWorker {
        specification: specification.clone(),
        owner: owner.clone(),
        worker,
        members,
        profile: true,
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
        candidate_phase: None,
        replaces: None,
        fit: None,
    }
}

/// Stand-in for tests that stage members or retain their pending tickets
/// explicitly, without committing an assignment to the Store.
#[cfg(target_os = "linux")]
fn synthetic_restarted_group(
    fixture: &mut RuntimeFixture,
    specification: &GroupSpecification,
    owner: &Assignment,
) -> GroupWorker {
    let mut group = restarting_group(fixture, specification, owner);
    group.worker.stage = Stage::Active;
    group.audio_permitted = true;
    run_members(&mut group);
    group
}

/// A restarted generation whose members have committed through the real
/// prepare, activate and confirm exchange.
#[cfg(target_os = "linux")]
fn restarted_group(
    fixture: &mut RuntimeFixture,
    specification: &GroupSpecification,
    owner: &Assignment,
) -> GroupWorker {
    let group = restarting_group(fixture, specification, owner);
    let previous = fixture.group.replace(group);
    for index in 0..specification.members.len() {
        fixture.activate_member(index);
    }
    std::mem::replace(&mut fixture.group, previous).unwrap()
}

/// Kills the group root by its own pidfd and waits for its exit.
#[cfg(target_os = "linux")]
fn kill_root(group: &mut GroupWorker) {
    group.worker.owned.force_stop_for_test();
    let deadline = Instant::now() + Duration::from_secs(5);
    while group.worker.owned.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "killed root did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Crashes the running group, lets the manager observe it, proves the
/// retirement and lets the manager retire the group. Returns the proof time.
#[cfg(target_os = "linux")]
fn crash_and_retire(fixture: &mut RuntimeFixture, mut group: GroupWorker) -> Instant {
    let request = group.worker.ticket.request;
    kill_root(&mut group);
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), group);
    server
        .poll_groups()
        .expect("a group crash is not a manager-wide error");
    let crashed = &server.groups["desk"];
    assert!(crashed.crashed && crashed.stopping);
    assert!(
        crashed
            .error
            .as_ref()
            .and_then(|problem| problem.message.as_deref())
            .is_some_and(|message| message.contains("source/cleanup"))
    );
    assert!(server.last_error.is_none());
    assert!(server.recovery.auto_restarting(RESTART_KEY));
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert_eq!(
        process_restart(&status, "A").unwrap().state,
        wlr_control::protocol::RestartState::Retiring
    );
    assert!(
        output_of(&status, "A").recovery.is_some(),
        "first failure stays visible"
    );
    let now = Instant::now();
    server.test_extinguish(RESTART_KEY, request, now).unwrap();
    server.poll_groups().unwrap();
    let retired = server.groups.remove("desk");
    assert!(retired.is_none(), "an extinct crashed group is retired");
    assert!(
        server
            .state
            .outputs
            .values()
            .all(|output| output.recovery_required.is_none() && output.pending.is_none())
    );
    now
}

fn code(server: &Server, error: &anyhow::Error) -> wlr_control::protocol::ErrorCode {
    super::super::control::error_code(error, server.uncertain)
}

/// The outputs `events` end the changes of: a change of a Shared process
/// ends with one `transaction` per member output (decision
/// `protocol/v2-without-groups`), here `["A", "B"]`.
#[cfg(target_os = "linux")]
fn event_outputs(events: &[wlr_control::protocol::Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            wlr_control::protocol::Event::Transaction { output, .. } => Some(output.as_str()),
            _ => None,
        })
        .collect()
}

/// Status entry of output `name`.
fn output_of<'a>(
    status: &'a wlr_control::protocol::Status,
    name: &str,
) -> &'a wlr_control::protocol::OutputStatus {
    status
        .outputs
        .iter()
        .find(|output| output.name == name)
        .unwrap_or_else(|| panic!("no output {name} in {status:?}"))
}

/// Restart record of the Shared process output `name` runs in (the former
/// `groups[].restart`, decision `protocol/v2-without-groups`).
#[cfg(target_os = "linux")]
fn process_restart(
    status: &wlr_control::protocol::Status,
    name: &str,
) -> Option<wlr_control::protocol::ProcessRestart> {
    output_of(status, name)
        .process
        .as_ref()
        .and_then(|process| process.restart.clone())
}

/// The restart record of group `desk`'s process as status reports it on
/// each connected member (`process.restart`). The CPU fixture's running
/// members never bind a surface, so status sees their outputs as not
/// connected and shows no process; the record is read where status reads it.
#[cfg(target_os = "linux")]
fn desk_restart(server: &Server) -> Option<wlr_control::protocol::ProcessRestart> {
    server.group_restart("desk").or_else(|| {
        server
            .group_audio_warning("desk")
            .and_then(|(_, restart)| restart)
    })
}

/// Status of the fixture's members A and B: every former group assertion
/// covers them now that a Shared process has no status entry of its own.
#[cfg(target_os = "linux")]
fn members_of(status: &wlr_control::protocol::Status) -> [&wlr_control::protocol::OutputStatus; 2] {
    [output_of(status, "A"), output_of(status, "B")]
}

/// Decision `manager/compositor-loss-is-a-restart`: the group takes the same
/// bounded restart as a crashed one, but not before a compositor answers.
#[cfg(target_os = "linux")]
#[test]
fn shared_group_returns_once_the_compositor_is_back() {
    use std::io::Write as _;
    use wlr_control::protocol::RestartState;
    use wlr_platform::{OutputsSnapshot, WatchedOutputs};

    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let mut group = fixture.group.take().unwrap();
    let request = group.worker.ticket.request;
    let receipt = json!({"event":"retired","request":request,"ok":false,"clean":true,
        "cause":"compositor-lost","error":"Wayland connection lost"});
    fixture
        .peer
        .write_all(format!("{receipt}\n").as_bytes())
        .unwrap();
    kill_root(&mut group);
    let server = &mut fixture.base.server;
    let watch = |server: &mut Server, outputs| {
        server.output_source.watch_snapshot = Some(OutputsSnapshot {
            revision: server.output_source.watch_revision + 1,
            outputs,
        });
        server.poll_outputs().unwrap();
    };
    watch(server, WatchedOutputs::CompositorLost);
    server.groups.insert("desk".into(), group);
    server.poll_groups().unwrap();
    assert!(server.groups["desk"].crashed);
    assert!(server.recovery.auto_restarting(RESTART_KEY));
    let now = Instant::now();
    server.test_extinguish(RESTART_KEY, request, now).unwrap();
    server.poll_groups().unwrap();
    assert!(server.groups.is_empty());
    assert_eq!(
        server.group_restart("desk").unwrap().state,
        RestartState::Waiting
    );
    assert!(
        server
            .state
            .outputs
            .values()
            .all(|output| output.recovery_required.is_none())
    );

    server.recovery.test_capability(&root);
    let due = now + Duration::from_secs(1);
    server.restart_automatically(due).unwrap();
    assert!(
        server.recovery.retry_due(RESTART_KEY, due, true),
        "nothing is launched on a dead display"
    );
    watch(server, WatchedOutputs::Connected(Vec::new()));
    server.restart_automatically(due).unwrap();
    // The attempt: this CPU capability refuses kernel admission.
    assert_eq!(
        server.group_restart("desk").unwrap().state,
        RestartState::Blocked
    );
}

#[cfg(target_os = "linux")]
#[test]
fn shared_crash_restarts_after_backoff_and_backoff_grows_on_repeat() {
    use wlr_control::protocol::{RestartState, Stage as WireStage};
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let group = fixture.group.take().unwrap();
    let specification = group.specification.clone();
    let owner = group.owner.clone();
    let proved = crash_and_retire(&mut fixture, group);
    let server = &mut fixture.base.server;
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    let restart = process_restart(&status, "A").unwrap();
    assert_eq!(restart.state, RestartState::Waiting);
    assert_eq!((restart.failures, restart.limit), (1, 5));
    assert_eq!(restart.retry_delay_ms, Some(1000));
    assert!(restart.project.contains("project-A"), "{}", restart.project);
    assert!(
        output_of(&status, "A").recovery.is_none(),
        "waiting is not a fault"
    );
    assert!(
        members_of(&status)
            .iter()
            .all(|member| member.stage == WireStage::Stopped)
    );
    assert!(
        !server
            .recovery
            .retry_due(RESTART_KEY, proved + Duration::from_millis(999), true)
    );
    assert!(
        server
            .recovery
            .retry_due(RESTART_KEY, proved + Duration::from_secs(1), true)
    );
    // An unqualified manager never launches a group.
    server
        .restart_groups(proved + Duration::from_secs(1))
        .unwrap();
    assert!(
        server
            .recovery
            .retry_due(RESTART_KEY, proved + Duration::from_secs(1), true)
    );

    // The restart (consume + a fresh generation) runs, then crashes again.
    assert!(
        server
            .recovery
            .consume_retry(RESTART_KEY, proved + Duration::from_secs(1), true)
    );
    let second = synthetic_restarted_group(&mut fixture, &specification, &owner);
    let proved = crash_and_retire(&mut fixture, second);
    let server = &mut fixture.base.server;
    let restart = process_restart(
        &server.wire_status(&mut super::super::control::WireCache::default()),
        "A",
    )
    .unwrap();
    assert_eq!(
        (restart.state, restart.failures),
        (RestartState::Waiting, 2)
    );
    assert_eq!(restart.retry_delay_ms, Some(2000));
    assert!(
        !server
            .recovery
            .retry_due(RESTART_KEY, proved + Duration::from_millis(1999), true)
    );

    // A qualified manager attempts the restart; this CPU capability refuses
    // kernel admission, which blocks further automatic attempts.
    server.recovery.test_capability(&root);
    server
        .restart_groups(proved + Duration::from_secs(2))
        .unwrap();
    assert!(server.groups.is_empty());
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert_eq!(
        process_restart(&status, "A").unwrap().state,
        RestartState::Blocked
    );
    assert!(
        output_of(&status, "A")
            .recovery
            .as_ref()
            .and_then(|problem| problem.message.as_deref())
            .unwrap()
            .contains("manager recover")
    );
    assert!(
        members_of(&status)
            .iter()
            .all(|member| member.stage == WireStage::RecoveryRequired)
    );
    assert!(
        !server
            .recovery
            .retry_due(RESTART_KEY, proved + Duration::from_secs(60), true)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn shared_restart_limit_is_a_visible_fault_with_project_and_count() {
    use wlr_control::protocol::{RestartState, Stage as WireStage};
    let mut fixture = restart_fixture();
    let group = fixture.group.take().unwrap();
    let proved = crash_and_retire(&mut fixture, group);
    let server = &mut fixture.base.server;
    for failure in 2..=5u64 {
        server
            .recovery
            .test_retired(RESTART_KEY, proved + Duration::from_secs(failure * 20));
    }
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    let group = output_of(&status, "A");
    let restart = process_restart(&status, "A").unwrap();
    assert_eq!(restart.state, RestartState::Exhausted);
    assert_eq!((restart.failures, restart.window_failures), (5, 5));
    let error = group
        .recovery
        .as_ref()
        .and_then(|problem| problem.message.as_deref())
        .unwrap();
    assert!(error.contains("failed 5 times in a row"), "{error}");
    assert!(error.contains(&restart.project), "{error}");
    assert!(error.contains("manager recover"), "{error}");
    assert!(
        members_of(&status)
            .iter()
            .all(|member| member.stage == WireStage::RecoveryRequired)
    );
    for output in &status.outputs {
        assert_eq!(output.stage, WireStage::RecoveryRequired, "{}", output.name);
        assert_eq!(
            output
                .recovery
                .as_ref()
                .and_then(|problem| problem.message.as_deref()),
            Some(error)
        );
    }
    assert!(!server.recovery.retry_due(
        RESTART_KEY,
        Instant::now() + Duration::from_secs(3600),
        true
    ));
    server
        .restart_groups(Instant::now() + Duration::from_secs(3600))
        .unwrap();
    assert!(server.groups.is_empty(), "no restart after the limit");
}

/// What a group may never change on an output it gave back: the ticket,
/// whether it runs, its last failure and its recovery requirement.
#[cfg(target_os = "linux")]
fn output_state(
    server: &Server,
    name: &str,
) -> (
    Option<Ticket>,
    bool,
    Option<wlr_control::protocol::Problem>,
    Option<wlr_control::protocol::Problem>,
) {
    let output = &server.state.outputs[name];
    (
        output.pending.as_ref().map(|pending| pending.ticket),
        output.running,
        output.last_failure.clone(),
        output.recovery_required.clone(),
    )
}

/// Audit F1 (decision `groups/removed-member-releases-own-output`): A left the
/// group (the plan moved it to a separate process, transition 2) and its output already
/// runs, or starts, as an independent output. The group then crashes and
/// retires; neither its failure nor its retirement nor its scope history
/// touches A's State, which now belongs to the independent worker.
#[cfg(target_os = "linux")]
#[test]
fn a_failing_group_leaves_the_state_of_an_output_it_released_alone() {
    for stage in [MemberStage::Detached, MemberStage::CancelledUnbound] {
        for running in [true, false] {
            let mut fixture = restart_fixture();
            let mut group = fixture.group.take().unwrap();
            let request = group.worker.ticket.request;
            let member = &mut group.members[0];
            member.stop_requested = true;
            member.stage = stage;
            let assignment = member.expected.assignment.clone();
            let (mut independent, _independent_peer) = fixture.base.cpu_worker("A");
            let server = &mut fixture.base.server;
            // The member's release, as the root's receipt does it.
            server.state.cancel("A");
            server.state.group_member_unbound("A").unwrap();
            // The independent output on A: committed and running, or still
            // starting with its own ticket.
            independent.ticket = server.state.begin(assignment, Instant::now()).unwrap();
            if running {
                let output = server.state.outputs.get_mut("A").unwrap();
                output.confirmed = output.pending.take().map(|pending| pending.assignment);
                output.running = true;
                server.active.insert("A".into(), independent);
            } else {
                server.candidates.insert("A".into(), independent);
            }
            let before = output_state(server, "A");

            kill_root(&mut group);
            server.groups.insert("desk".into(), group);
            server
                .poll_groups()
                .expect("a group crash is not a manager-wide error");
            assert!(server.groups["desk"].crashed, "{stage:?} running={running}");
            assert_eq!(
                output_state(server, "A"),
                before,
                "group failure, {stage:?} running={running}"
            );

            server
                .test_extinguish(RESTART_KEY, request, Instant::now())
                .unwrap();
            server.poll_groups().unwrap();
            assert!(
                server.groups.is_empty(),
                "an extinct crashed group is retired"
            );
            assert_eq!(
                output_state(server, "A"),
                before,
                "group retirement, {stage:?} running={running}"
            );
            // The member that stayed in the group is retired as before.
            let b = &server.state.outputs["B"];
            assert!(b.pending.is_none() && b.recovery_required.is_none());
        }
    }
}

/// Every member of `group` runs: committed and showing its frames.
#[cfg(target_os = "linux")]
fn run_members(group: &mut GroupWorker) {
    for member in &mut group.members {
        member.stage = MemberStage::Active;
        member.committed = true;
        member.historical_presents = 1;
        member.actual_confirmed = true;
    }
}

/// Member `index` of the running `group` reports `member-failed` over the
/// root's real event stream; the manager fails the whole group, the root
/// exits, its scope is extinct at `at`, and the manager retires the
/// generation.
#[cfg(target_os = "linux")]
fn fail_member_and_retire(
    fixture: &mut RuntimeFixture,
    group: GroupWorker,
    index: usize,
    at: Instant,
) {
    let root = group.worker.ticket.request;
    let message = Message::Member {
        address: group.members[index].expected.address.clone(),
        event: MemberEvent::MemberFailed("member surface lost".into()),
    };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    send(
        &mut fixture.peer,
        &json!({"event":"shared-member","request":root,"message":message}),
    )
    .unwrap();
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), group);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !server.groups["desk"].crashed {
        assert!(Instant::now() < deadline, "member failure not observed");
        server
            .poll_groups()
            .expect("a member failure is not a manager-wide error");
        std::thread::sleep(Duration::from_millis(5));
    }
    let failed = &server.groups["desk"];
    assert!(failed.stopping, "the failed group's root is stopped");
    assert!(
        failed
            .error
            .as_ref()
            .and_then(|problem| problem.message.as_deref())
            .is_some_and(|error| error.contains("member surface lost")),
        "{:?}",
        failed.error
    );
    assert!(server.last_error.is_none());
    assert!(server.recovery.auto_restarting(RESTART_KEY));
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert_eq!(
        process_restart(&status, "A").unwrap().state,
        wlr_control::protocol::RestartState::Retiring
    );
    kill_root(server.groups.get_mut("desk").unwrap());
    server.poll_groups().unwrap();
    server.test_extinguish(RESTART_KEY, root, at).unwrap();
    server.poll_groups().unwrap();
    assert!(
        server.groups.is_empty(),
        "an extinct failed group is retired"
    );
}

/// Audit F2 (decision `shared/member-failure-is-group-failure`): a member of a
/// running group fails. The group fails as a whole, retires, and the bounded
/// restart brings it back; the member's output shows frames again.
#[cfg(target_os = "linux")]
#[test]
fn a_failed_member_restarts_its_group_and_its_output_shows_frames_again() {
    use wlr_control::protocol::RestartState;
    let mut fixture = restart_fixture();
    let mut group = fixture.group.take().unwrap();
    run_members(&mut group);
    let specification = group.specification.clone();
    let owner = group.owner.clone();
    let failed_at = Instant::now();
    fail_member_and_retire(&mut fixture, group, 0, failed_at);

    let server = &mut fixture.base.server;
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    let restart = process_restart(&status, "A").unwrap();
    assert_eq!(restart.state, RestartState::Waiting);
    assert_eq!((restart.failures, restart.limit), (1, 5));
    assert_eq!(restart.retry_delay_ms, Some(1000));
    assert!(
        server
            .state
            .outputs
            .values()
            .all(|output| output.recovery_required.is_none() && output.pending.is_none())
    );
    assert!(
        !server
            .recovery
            .retry_due(RESTART_KEY, failed_at + Duration::from_millis(999), true)
    );
    // The restart takes its attempt after the backoff; the CPU fixture
    // cannot spawn a real root (kernel admission), so the fresh generation
    // is built as `restart_groups` launches it.
    assert!(
        server
            .recovery
            .consume_retry(RESTART_KEY, failed_at + Duration::from_secs(1), true)
    );
    fixture.group = Some(restarting_group(&mut fixture, &specification, &owner));
    // A through the real Prepare/Activate/Confirm/commit exchange.
    fixture.activate_first();
    let a = &fixture.base.server.state.outputs["A"];
    assert!(a.running, "the failed member's output shows frames again");
    assert!(a.pending.is_none() && a.recovery_required.is_none());
}

/// Audit F2 (decisions `shared/member-failure-is-group-failure`,
/// `groups/unified-restart-backoff-policy`): member failures in a row restart
/// the group after 1, 2, 4, 8 s; the fifth stops the restart with the fault
/// of a failed group.
#[cfg(target_os = "linux")]
#[test]
fn member_failures_in_a_row_stop_the_group_restart_at_the_policy_limit() {
    use wlr_control::protocol::{RestartState, Stage as WireStage};
    let mut fixture = restart_fixture();
    let mut group = fixture.group.take().unwrap();
    run_members(&mut group);
    let specification = group.specification.clone();
    let owner = group.owner.clone();
    let mut at = Instant::now();
    for failure in 1..=5 {
        fail_member_and_retire(&mut fixture, group, failure % 2, at);
        let server = &mut fixture.base.server;
        let status = server.wire_status(&mut super::super::control::WireCache::default());
        let restart = process_restart(&status, "A").unwrap();
        assert_eq!(restart.failures as usize, failure);
        if failure == 5 {
            break;
        }
        assert_eq!(restart.state, RestartState::Waiting, "failure {failure}");
        let delay = Duration::from_secs(1 << (failure - 1));
        assert_eq!(
            restart.retry_delay_ms,
            Some(delay.as_millis() as u64),
            "failure {failure}"
        );
        at += delay;
        assert!(server.recovery.consume_retry(RESTART_KEY, at, true));
        group = synthetic_restarted_group(&mut fixture, &specification, &owner);
    }

    let server = &mut fixture.base.server;
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    let group = output_of(&status, "A");
    let restart = process_restart(&status, "A").unwrap();
    assert_eq!(restart.state, RestartState::Exhausted);
    let error = group
        .recovery
        .as_ref()
        .and_then(|problem| problem.message.as_deref())
        .unwrap();
    assert!(error.contains("failed 5 times in a row"), "{error}");
    assert!(error.contains("manager recover"), "{error}");
    assert!(
        members_of(&status)
            .iter()
            .all(|member| member.stage == WireStage::RecoveryRequired)
    );
    let later = at + Duration::from_secs(3600);
    assert!(!server.recovery.retry_due(RESTART_KEY, later, true));
    server.restart_groups(later).unwrap();
    assert!(server.groups.is_empty(), "no restart after the limit");
}

#[cfg(target_os = "linux")]
#[test]
fn shared_stop_cancels_restart_while_retiring_and_while_waiting() {
    let mut fixture = restart_fixture();
    let mut group = fixture.group.take().unwrap();
    let request = group.worker.ticket.request;
    kill_root(&mut group);
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), group);
    server.poll_groups().unwrap();
    // Stop reaches a root without a control channel: no write, no EPIPE.
    run_accepted(server, Request::Stop { outputs: None })
        .expect("stop of a crashed group needs no worker reply");
    assert!(server.enabled.is_empty());
    assert!(!server.recovery.auto_restarting(RESTART_KEY));
    let now = Instant::now();
    server.test_extinguish(RESTART_KEY, request, now).unwrap();
    server.poll_groups().unwrap();
    assert!(server.groups.is_empty());
    assert!(
        !server
            .recovery
            .retry_due(RESTART_KEY, now + Duration::from_secs(60), true)
    );
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert!(
        process_restart(&status, "A").is_none(),
        "a user stop is no fault"
    );
    assert!(output_of(&status, "A").recovery.is_none());
    assert!(server.last_error.is_none());

    // Waiting for the backoff: stop cancels the pending attempt.
    let mut fixture = restart_fixture();
    let group = fixture.group.take().unwrap();
    let proved = crash_and_retire(&mut fixture, group);
    let server = &mut fixture.base.server;
    assert!(
        server
            .recovery
            .retry_due(RESTART_KEY, proved + Duration::from_secs(1), true)
    );
    run_accepted(server, Request::Stop { outputs: None }).unwrap();
    assert!(
        !server
            .recovery
            .retry_due(RESTART_KEY, proved + Duration::from_secs(1), true)
    );
    assert!(
        !server
            .recovery
            .retry_due(RESTART_KEY, proved + Duration::from_secs(1), false)
    );
    server
        .restart_groups(proved + Duration::from_secs(1))
        .unwrap();
    assert!(server.groups.is_empty());
}

/// Transition 4 of decision `shared/auto-topology`: `recover` of one output
/// of a Shared process whose restarts are exhausted recovers the whole
/// process (decision `shared/member-failure-is-group-failure`): accepted in
/// one revision, the manager error cleared, the launch of the process owed
/// for both monitors, and each of them named — its `transaction` and its
/// `process.peers`. (It was `not-supported` for a member.)
#[cfg(target_os = "linux")]
#[test]
fn shared_recover_of_one_output_recovers_its_whole_process() {
    use wlr_control::protocol::{OutputSet, Reply, Request, ServerFrame, TransactionPhase};

    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let mut group = fixture.group.take().unwrap();
    let request = group.worker.ticket.request;
    kill_root(&mut group);
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), group);
    server.poll_groups().unwrap();
    server.recovery.test_capability(&root);
    let now = Instant::now();
    server.test_extinguish(RESTART_KEY, request, now).unwrap();
    server.poll_groups().unwrap();
    poll_member_outputs(server);
    for failure in 2..=5u64 {
        server
            .recovery
            .test_retired(RESTART_KEY, now + Duration::from_secs(failure));
    }
    assert!(server.recovery.exhausted(RESTART_KEY));
    assert_eq!(server.enabled, ["A", "B"].map(String::from).into());
    server.last_error = Some(wlr_control::protocol::Problem::new(
        wlr_control::protocol::ProblemCode::InternalError,
        "stale manager-wide error",
    ));
    server.events = Default::default();
    let revision = server.revision;
    // The CPU capability refuses kernel admission at spawn, after the
    // accepted recover already took effect.
    let reply = run_accepted(
        server,
        Request::Recover {
            outputs: Some(OutputSet::new(vec!["A".into()]).unwrap()),
        },
    )
    .expect("recover of A is accepted despite the later launch failure");
    let ServerFrame::Result {
        reply: Reply::Accepted {
            revision: accepted,
            status,
        },
        ..
    } = reply
    else {
        panic!("expected accepted recover, got {reply:?}");
    };
    assert_eq!(accepted, revision + 1);
    assert!(
        status.revision > accepted,
        "the launch failure is saved separately"
    );
    assert!(
        server.last_error.is_none(),
        "recover clears the manager error"
    );
    assert_eq!(server.enabled, ["A", "B"].map(String::from).into());
    assert_eq!(
        output_sets::revisions(server, TransactionPhase::Failed),
        [
            ("A".to_owned(), revision + 1),
            ("B".to_owned(), revision + 1)
        ],
        "the launch of the whole process was attempted for both monitors, \
         under the one accepted revision"
    );
    assert_eq!(output_sets::transactions(server).len(), 2);
    let process = |name: &str| {
        status
            .outputs
            .iter()
            .find(|output| output.name == name)
            .and_then(|output| output.process.clone())
            .unwrap()
    };
    assert_eq!(process("A").peers, ["B"], "status names the other monitor");
    assert_eq!(process("A").id, process("B").id);
}

#[cfg(target_os = "linux")]
#[test]
fn mixed_recover_validates_independent_subset() {
    use crate::manager_runtime::group_edit::GroupEntry;
    use crate::manager_runtime::tests::Fixture;
    use wlr_control::protocol::{
        ErrorCode, Event, OutputSet, ProblemCode, Reply, ServerFrame, TransactionPhase,
    };

    let mut base = Fixture::new();
    let a = base.scene_assignment("A");
    let b = base.scene_assignment("B");
    let c = Assignment {
        output: "C".into(),
        ..a.clone()
    };
    base.install(vec![a, b.clone(), c]);
    let (mut single, _single_peer) = base.cpu_worker("B");
    let server = &mut base.server;
    let mut desired = server.desired_edit();
    desired.groups.push(GroupEntry {
        id: "desk".into(),
        members: vec!["A".into(), "C".into()],
    });
    server.set_desired(&desired).unwrap();
    server.enabled.extend(["A", "B", "C"].map(String::from));
    server.recovery.test_capability(&base.root);
    single.ticket = server.state.begin(b, Instant::now()).unwrap();
    server.state.cancel("B");
    server.state.outputs.get_mut("B").unwrap().running = true;
    server
        .recovery
        .test_hold_unfenced_generation("B", single.ticket);
    server.active.insert("B".into(), single);

    let failure = "Shared root failed before the first frame";
    server.recovery.block_group(RESTART_KEY, failure);
    for name in ["A", "C"] {
        server
            .state
            .cleanup_refused(name, ProblemCode::RestartBlocked, failure)
            .unwrap();
    }
    server.persist(None, true).unwrap();
    server.events = Default::default();
    let independent = |server: &Server| {
        let worker = &server.active["B"];
        assert!(worker.stop == WorkerStop::NotRequested);
        (worker.ticket, worker.owned.id(), worker.stage)
    };
    let b_before = independent(server);
    let barriers = |server: &Server| {
        ["A", "C"].map(|name| server.state.outputs[name].recovery_required.clone())
    };
    let before = barriers(server);
    let revision = server.revision;
    let saved = server.store.read().unwrap();

    let result = run_accepted(
        server,
        Request::Recover {
            outputs: Some(OutputSet::new(vec!["A".into(), "B".into()]).unwrap()),
        },
    )
    .unwrap_err();
    assert_eq!(code(server, &result), ErrorCode::RecoveryRequired);
    assert_eq!(server.revision, revision);
    assert_eq!(server.store.read().unwrap(), saved);
    assert_eq!(server.desired_edit(), desired);
    assert_eq!(barriers(server), before);
    assert!(
        server
            .recovery
            .episode(RESTART_KEY)
            .unwrap()
            .awaits_recover()
    );
    assert!(server.groups.is_empty() && server.group_candidates.is_empty());
    assert!(server.launches.is_empty() && server.candidates.is_empty());
    assert_eq!(independent(server), b_before);
    assert!(output_sets::transactions(server).is_empty());

    let scopes = base.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let (root, peer) = base.cpu_worker(RESTART_KEY);
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    transitions::seam::hand_in_group_root(root, scopes);
    let mut fixture = RuntimeFixture {
        base,
        group: None,
        peer,
    };
    let server = &mut fixture.base.server;
    let reply = run_accepted(server, Request::Recover { outputs: None }).unwrap();
    let ServerFrame::Result {
        reply: Reply::Accepted {
            revision: accepted, ..
        },
        ..
    } = reply
    else {
        panic!("expected accepted recover, got {reply:?}");
    };
    assert_eq!(accepted, revision + 1);
    assert_eq!(barriers(server), [None, None]);
    for name in ["A", "C"] {
        assert_eq!(server.rejections.owed(name), Some(accepted));
    }
    assert!(server.rejections.owed("B").is_none());
    assert!(!server.launch_owed_for("B"));
    assert!(server.candidates.is_empty());
    assert_eq!(independent(server), b_before);
    assert!(output_sets::transactions(server).is_empty());

    let request = server.groups["desk"].worker.ticket.request;
    send(
        &mut fixture.peer,
        &json!({"event":"shared-profile-prepared","request":request}),
    )
    .unwrap();
    server.poll().unwrap();
    fixture.group = server.groups.remove("desk");
    fixture.activate_member(0);
    fixture.activate_member(1);
    let server = &mut fixture.base.server;
    server
        .groups
        .insert("desk".into(), fixture.group.take().unwrap());
    let assert_recovered = |server: &Server| {
        let events: Vec<_> = server
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Transaction {
                    output,
                    revision,
                    phase,
                    ..
                } => Some((output.as_str(), *revision, *phase)),
                _ => None,
            })
            .collect();
        assert_eq!(
            events,
            [
                ("A", accepted, TransactionPhase::Committed),
                ("C", accepted, TransactionPhase::Committed),
            ]
        );
        for name in ["A", "B", "C"] {
            assert!(server.state.outputs[name].running);
            assert!(server.rejections.owed(name).is_none());
        }
        assert_eq!(independent(server), b_before);
    };
    assert_recovered(server);
    for _ in 0..2 {
        server.poll().unwrap();
        server.settle_transactions();
        assert_recovered(server);
    }
}

#[test]
fn apply_under_manager_error_is_allowed_only_when_nothing_is_owned() {
    let mut fixture = super::super::tests::Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fixture.install(vec![assignment.clone()]);
    fs::write(
        assignment.project.join("project.json"),
        br#"{"type":"application","file":"unused"}"#,
    )
    .unwrap();
    let apply = apply_request(&[assignment], None, None);
    fixture.server.last_error = Some(wlr_control::protocol::Problem::new(
        wlr_control::protocol::ProblemCode::InternalError,
        "earlier failure",
    ));
    let (worker, _peer) = fixture.cpu_worker("CPU-1");
    fixture.server.quarantine.push(worker);
    let error = run_accepted(&mut fixture.server, apply.clone()).unwrap_err();
    assert_eq!(
        code(&fixture.server, &error),
        wlr_control::protocol::ErrorCode::RecoveryRequired
    );
    assert!(error.to_string().contains("earlier failure"), "{error:#}");
    let mut worker = fixture.server.quarantine.pop().unwrap();
    worker.owned.force_stop_for_test();
    // Nothing owned: the guard passes and the request meets its own preflight.
    let error = run_accepted(&mut fixture.server, apply).unwrap_err();
    assert_eq!(
        code(&fixture.server, &error),
        wlr_control::protocol::ErrorCode::PreflightFailed,
        "{error:#}"
    );
    fixture.server.quarantine.push(worker);
}

/// Moves the fixture's group into the server as a running group whose root
/// is `Active` and whose members both wait for their outputs.
fn install_waiting_group(fixture: &mut RuntimeFixture) {
    let mut group = fixture.group.take().unwrap();
    group.worker.stage = Stage::Active;
    assert!(
        group
            .members
            .iter()
            .all(|member| member.stage == MemberStage::Waiting)
    );
    fixture.base.server.groups.insert("desk".into(), group);
}

/// The loop sleeps through members waiting for their outputs and wakes for
/// the earliest member gate; members between stages keep the poll tick.
#[test]
fn shared_runtime_next_poll_follows_member_deadline_not_a_tick() {
    let mut fixture = RuntimeFixture::new();
    install_waiting_group(&mut fixture);
    let server = &mut fixture.base.server;
    let now = Instant::now();
    assert_eq!(server.next_poll(now), None, "waiting members sleep");
    let gate = now + Duration::from_secs(7);
    server.groups.get_mut("desk").unwrap().members[1].deadline = Some(gate);
    assert_eq!(server.next_poll(now), Some(gate), "member gate wakes");
    server.groups.get_mut("desk").unwrap().members[0].stage = MemberStage::Preparing;
    assert_eq!(
        server.next_poll(now),
        Some(now + super::super::event_loop::POLL_TICK),
        "a member between stages is polled"
    );
}

#[test]
fn shared_runtime_idle_loop_with_waiting_members_does_not_wake() {
    use super::super::event_loop::tests::Running;
    let mut fixture = RuntimeFixture::new();
    install_waiting_group(&mut fixture);
    let running = Running::start(&mut fixture.base);
    running.settle();
    let before = running.iterations();
    std::thread::sleep(Duration::from_secs(1));
    let idle = running.iterations() - before;
    eprintln!("idle iterations in 1 s with waiting members: {idle}");
    assert!(idle <= 1, "idle loop woke {idle} times in 1 s");
    running.finish(&mut fixture.base);
}

#[test]
fn shared_runtime_waiting_member_wakes_the_loop_at_its_deadline() {
    use super::super::{control::DIAGNOSTICS_REFRESH, event_loop::tests::Running};
    let mut fixture = RuntimeFixture::new();
    install_waiting_group(&mut fixture);
    // Past the one diagnostics flush: only the gate can wake the loop then.
    let gate = Instant::now() + 2 * DIAGNOSTICS_REFRESH;
    fixture.base.server.groups.get_mut("desk").unwrap().members[1].deadline = Some(gate);
    let running = Running::start(&mut fixture.base);
    let mut before = 0;
    loop {
        let seen = running.iterations();
        if Instant::now() >= gate {
            break;
        }
        before = seen;
        std::thread::sleep(Duration::from_millis(1));
    }
    eprintln!("iterations before the member's gate: {before}");
    assert!(before <= 2, "loop iterated {before} times before the gate");
    // The counter moves at the start of an iteration, so the second one from
    // here proves that one after the gate got through `poll`. The detaching
    // member keeps the poll tick; a missed gate leaves the loop asleep until
    // the root child ends by itself after a minute.
    let at_gate = running.iterations();
    while running.iterations() < at_gate + 2 {
        running
            .next_iteration(Duration::from_secs(30))
            .expect("the member's gate wakes the loop");
    }
    running.finish(&mut fixture.base);
    let member = &fixture.base.server.groups["desk"].members[1];
    assert_eq!(
        member.stage,
        MemberStage::Detaching,
        "the expired gate retires only this member"
    );
    assert_eq!(
        fixture.base.server.groups["desk"].members[0].stage,
        MemberStage::Waiting
    );
}

// Restart deadlines in the event-driven loop (decision `manager/restart-deadlines-in-loop`): a backoff and a
// stable run end without any event, so `next_poll` carries their ends.

/// A crashed and retired group in its second backoff (2 s): longer than the
/// one diagnostics flush after start-up, so the restart is a wake of its own.
/// Returns when the backoff ends.
#[cfg(target_os = "linux")]
fn group_in_second_backoff(fixture: &mut RuntimeFixture) -> Instant {
    let group = fixture.group.take().unwrap();
    crash_and_retire(fixture, group);
    let server = &mut fixture.base.server;
    let failed = Instant::now();
    server.recovery.test_retired(RESTART_KEY, failed);
    let restart = process_restart(
        &server.wire_status(&mut super::super::control::WireCache::default()),
        "A",
    )
    .unwrap();
    assert_eq!(
        (restart.state, restart.retry_delay_ms),
        (wlr_control::protocol::RestartState::Waiting, Some(2000))
    );
    assert!(server.groups.is_empty() && server.owns_nothing());
    failed + Duration::from_secs(2)
}

#[cfg(target_os = "linux")]
#[test]
fn shared_restart_backoff_is_a_loop_deadline_not_a_tick() {
    let mut fixture = restart_fixture();
    let due = group_in_second_backoff(&mut fixture);
    let server = &fixture.base.server;
    let now = Instant::now();
    assert!(!server.recovery.retiring(), "nothing is polled by the tick");
    assert_eq!(server.next_poll(now), Some(due), "the backoff end wakes");
}

/// (a) An idle loop without any other event restarts the group when its
/// retry delay ends, and does not iterate before that.
#[cfg(target_os = "linux")]
#[test]
fn shared_restart_fires_at_retry_delay_in_an_idle_loop() {
    use super::super::event_loop::tests::{PROMPT, Running};
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let due = group_in_second_backoff(&mut fixture);
    // Qualified: the restart is attempted; this CPU capability refuses kernel
    // admission, which blocks the episode and shows the attempt in status.
    fixture.base.server.recovery.test_capability(&root);
    let running = Running::start(&mut fixture.base);
    while running.iterations() == 0 {
        std::thread::yield_now();
    }
    // Start-up and the one diagnostics flush 1 s later, nothing else.
    std::thread::sleep(due.saturating_duration_since(Instant::now() + PROMPT));
    let before = running.iterations();
    eprintln!("iterations before the retry delay ended: {before}");
    assert!(
        before <= 2,
        "loop iterated {before} times before the deadline"
    );
    running
        .next_iteration(Duration::from_secs(3))
        .expect("the retry delay wakes the idle loop");
    let late = Instant::now().saturating_duration_since(due);
    eprintln!("restart iteration {late:?} after the retry delay");
    assert!(
        Instant::now() >= due && late < PROMPT,
        "restart iteration {late:?} after the deadline"
    );
    // The counter moves at the start of an iteration; let it reach `poll`
    // before the stop, which would end it first.
    std::thread::sleep(PROMPT);
    running.finish(&mut fixture.base);
    let server = &mut fixture.base.server;
    let restart = process_restart(
        &server.wire_status(&mut super::super::control::WireCache::default()),
        "A",
    )
    .unwrap();
    assert_eq!(
        restart.state,
        wlr_control::protocol::RestartState::Blocked,
        "the restart was attempted: {restart:?}"
    );
    assert!(!server.recovery.retry_due(RESTART_KEY, Instant::now(), true));
}

/// (b) A due restart blocked by a state no time changes (here: no delegated
/// capability) wakes the loop once at its deadline, then the loop sleeps
/// instead of polling it on the tick.
#[cfg(target_os = "linux")]
#[test]
fn shared_restart_blocked_after_its_deadline_does_not_spin() {
    use super::super::event_loop::tests::{PROMPT, Running};
    let mut fixture = restart_fixture();
    let due = group_in_second_backoff(&mut fixture);
    let running = Running::start(&mut fixture.base);
    std::thread::sleep(due.saturating_duration_since(Instant::now()) + PROMPT);
    let before = running.iterations();
    std::thread::sleep(Duration::from_secs(1) + Duration::from_millis(200));
    let idle = running.iterations() - before;
    eprintln!("iterations in 1.2 s after a blocked retry came due: {idle}");
    // At most the diagnostics flush after the deadline iteration.
    assert!(idle <= 1, "blocked retry woke the loop {idle} times");
    running.finish(&mut fixture.base);
    let server = &fixture.base.server;
    assert!(
        server.recovery.retry_due(RESTART_KEY, Instant::now(), true),
        "still due, only blocked"
    );
    assert!(server.groups.is_empty(), "no restart without capability");
}

/// (b) A restarted group that runs `STABLE_RUN` resets its failures in a
/// row; the loop wakes for that end instead of polling the running group.
#[cfg(target_os = "linux")]
#[test]
fn shared_restart_stable_run_end_is_a_loop_deadline() {
    use super::super::event_loop::tests::Running;
    let mut fixture = restart_fixture();
    let group = fixture.group.take().unwrap();
    let specification = group.specification.clone();
    let owner = group.owner.clone();
    let proved = crash_and_retire(&mut fixture, group);
    assert!(fixture.base.server.recovery.consume_retry(
        RESTART_KEY,
        proved + Duration::from_secs(1),
        true
    ));
    let restarted = synthetic_restarted_group(&mut fixture, &specification, &owner);
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), restarted);
    assert!(server.group_running(RESTART_KEY));
    let now = Instant::now();
    assert_eq!(
        server.next_poll(now),
        Some(now + super::super::event_loop::POLL_TICK),
        "the start of the run is recorded on the next pass"
    );
    let before = Instant::now();
    server.poll_owned_recovery().unwrap();
    let after = Instant::now();
    let due = server.next_poll(after).expect("the stable run end wakes");
    assert!(
        due >= before + Duration::from_secs(60) && due <= after + Duration::from_secs(60),
        "stable run end {:?} after the observation",
        due.saturating_duration_since(before)
    );
    let restart = desk_restart(server).unwrap();
    assert_eq!(
        restart.state,
        wlr_control::protocol::RestartState::Restarted
    );
    // The run counts from the observation: once it is old enough, the next
    // pass resets the failures and the deadline disappears.
    server
        .recovery
        .test_running_since(RESTART_KEY, before - Duration::from_secs(61));
    server.poll_owned_recovery().unwrap();
    assert!(
        desk_restart(server).is_none(),
        "a stable run clears the restart state"
    );
    assert_eq!(
        server.next_poll(Instant::now()),
        None,
        "then the loop sleeps"
    );
    // While the run lasts, the idle loop does not wake for it.
    server
        .recovery
        .test_running_since(RESTART_KEY, Instant::now());
    let running = Running::start(&mut fixture.base);
    running.settle();
    let before = running.iterations();
    std::thread::sleep(Duration::from_secs(1));
    let idle = running.iterations() - before;
    assert!(idle <= 1, "running group woke the loop {idle} times");
    running.finish(&mut fixture.base);
}

/// The running group of [`restart_fixture`] with live controller audio whose
/// synthetic actor fails: with `event` the actor first reports the fault (as
/// the live underrun did), without it the actor only joins with it. Returns
/// the root request; the fault is not yet observed.
/// The root's control channel is closed, so it cannot take `audio-detach`:
/// the sound fault takes the group failure path of decision `groups/shared-sound-failure-is-group-failure`. A root that
/// takes it keeps running without sound (decision `groups/sound-failure-keeps-picture`, see
/// [`group_with_detachable_failing_audio`]).
#[cfg(target_os = "linux")]
fn group_with_failing_audio(fixture: &mut RuntimeFixture, event: bool) -> u64 {
    fixture.peer = UnixStream::pair().unwrap().0;
    group_with_detachable_failing_audio(fixture, event)
}

#[cfg(target_os = "linux")]
fn group_with_detachable_failing_audio(fixture: &mut RuntimeFixture, event: bool) -> u64 {
    let (mut output, events, _commands) = crate::managed_audio::Output::cpu_channel();
    if event {
        events
            .send(crate::managed_audio::Event::Fault(
                "PulseAudio playback underrun".into(),
            ))
            .unwrap();
    }
    output.cpu_retirement(Some("PulseAudio playback underrun".into()));
    install_live_group_audio(fixture, output)
}

#[cfg(target_os = "linux")]
fn install_live_group_audio(
    fixture: &mut RuntimeFixture,
    output: crate::managed_audio::Output,
) -> u64 {
    let mut group = fixture.group.take().unwrap();
    group.audio_started = true;
    let request = group.worker.ticket.request;
    let server = &mut fixture.base.server;
    server.audio.insert(
        RESTART_KEY.into(),
        super::super::controller_audio::Slot::test_live(
            output,
            &group.owner.project,
            group.owner.assets.as_deref(),
            request,
        ),
    );
    server.groups.insert("desk".into(), group);
    request
}

/// Polls controller audio until the failed actor is released; none of the
/// polls may report a manager-wide error.
#[cfg(target_os = "linux")]
fn observe_audio_failure(server: &mut Server) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.audio.contains_key(RESTART_KEY) {
        server
            .poll_controller_audio()
            .expect("a group audio fault is not a manager-wide error");
        assert!(
            Instant::now() < deadline,
            "failed audio actor never released"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Root retirement after the stop the audio failure sent, then the
/// extinction proof; the manager retires the group.
#[cfg(target_os = "linux")]
fn retire_failed_group(fixture: &mut RuntimeFixture, request: u64) -> Instant {
    let server = &mut fixture.base.server;
    kill_root(server.groups.get_mut("desk").unwrap());
    server.poll_groups().unwrap();
    let now = Instant::now();
    server.test_extinguish(RESTART_KEY, request, now).unwrap();
    server.poll_groups().unwrap();
    assert!(
        server.groups.is_empty(),
        "an extinct failed group is retired"
    );
    now
}

#[cfg(target_os = "linux")]
#[test]
fn shared_audio_fault_restarts_the_group_like_a_crashed_root() {
    use wlr_control::protocol::RestartState;
    for event in [true, false] {
        let mut fixture = restart_fixture();
        let request = group_with_failing_audio(&mut fixture, event);
        let server = &mut fixture.base.server;
        observe_audio_failure(server);
        let group = &server.groups["desk"];
        assert!(group.crashed && group.stopping, "event={event}");
        assert!(
            group
                .error
                .as_ref()
                .and_then(|problem| problem.message.as_deref())
                .is_some_and(|message| message.contains("underrun")),
            "{:?}",
            group.error
        );
        assert!(server.last_error.is_none(), "event={event}");
        assert!(server.recovery.auto_restarting(RESTART_KEY));
        let status = server.wire_status(&mut super::super::control::WireCache::default());
        assert_eq!(
            process_restart(&status, "A").unwrap().state,
            RestartState::Retiring
        );

        let proved = retire_failed_group(&mut fixture, request);
        let server = &mut fixture.base.server;
        let status = server.wire_status(&mut super::super::control::WireCache::default());
        let restart = process_restart(&status, "A").unwrap();
        assert_eq!(restart.state, RestartState::Waiting);
        assert_eq!((restart.failures, restart.limit), (1, 5));
        assert_eq!(restart.retry_delay_ms, Some(1000));
        assert!(server.last_error.is_none());
        assert!(server.owns_nothing());
        assert!(
            server
                .state
                .outputs
                .values()
                .all(|output| output.recovery_required.is_none() && output.pending.is_none())
        );
        assert!(
            server
                .recovery
                .retry_due(RESTART_KEY, proved + Duration::from_secs(1), true)
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn shared_audio_fault_before_first_frame_blocks_restart() {
    use wlr_control::protocol::RestartState;
    let mut fixture = restart_fixture();
    fixture.group.as_mut().unwrap().worker.stage = Stage::Prepared;
    let request = group_with_failing_audio(&mut fixture, true);
    observe_audio_failure(&mut fixture.base.server);
    assert!(fixture.base.server.last_error.is_none());
    retire_failed_group(&mut fixture, request);
    let server = &mut fixture.base.server;
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert_eq!(
        process_restart(&status, "A").unwrap().state,
        RestartState::Blocked
    );
    assert!(!server.recovery.retry_due(
        RESTART_KEY,
        Instant::now() + Duration::from_secs(60),
        true
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn shared_audio_persist_error_retains_unjoined_slot() {
    let mut fixture = restart_fixture();
    // The closed root channel makes audio-detach fail, so the group records the fault.
    fixture.peer = UnixStream::pair().unwrap().0;
    let (output, events, _commands) = crate::managed_audio::Output::cpu_channel();
    let request = install_live_group_audio(&mut fixture, output);
    let server = &mut fixture.base.server;
    let epoch = server.audio[RESTART_KEY].status()["actor_epoch"]
        .as_u64()
        .unwrap();
    events
        .send(crate::managed_audio::Event::Fault(
            "playback underrun".into(),
        ))
        .unwrap();
    server.store.fail_next_directory_sync();

    let error = server.poll_controller_audio().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected post-rename directory sync failure"),
        "{error:#}"
    );
    assert!(server.groups["desk"].terminal.audio.is_none());
    assert_eq!(
        server
            .audio
            .get(RESTART_KEY)
            .map(controller_audio::Slot::test_view),
        Some(("Failed".to_owned(), request, request, false))
    );
    assert_eq!(server.audio[RESTART_KEY].status()["actor_epoch"], epoch);

    server
        .audio
        .get_mut(RESTART_KEY)
        .unwrap()
        .test_actor_retired();
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.audio.contains_key(RESTART_KEY) {
        server.poll_controller_audio().unwrap();
        assert!(
            Instant::now() < deadline,
            "failed audio actor never released"
        );
        std::thread::yield_now();
    }
    let terminal = server.groups["desk"].terminal.audio.as_ref().unwrap();
    assert_eq!(terminal["kind"], "actor-joined");
    assert_eq!(terminal["request"], request);
    assert_eq!(terminal["actor_epoch"], epoch);
    assert!(terminal["operational_fault"].is_null());
}

#[cfg(target_os = "linux")]
#[test]
fn shared_audio_persist_error_retains_joined_slot_until_release() {
    let mut fixture = restart_fixture();
    let request = group_with_failing_audio(&mut fixture, false);
    let server = &mut fixture.base.server;
    server.recovery.bind_audio(RESTART_KEY, request, request);
    server.recovery.submit_audio(RESTART_KEY, request, request);
    server.store.fail_next_directory_sync();

    let deadline = Instant::now() + Duration::from_secs(5);
    let error = loop {
        match server.poll_controller_audio() {
            Err(error) => break error,
            Ok(()) => {
                assert!(Instant::now() < deadline, "audio join fault never observed");
                std::thread::yield_now();
            }
        }
    };
    assert!(
        error
            .to_string()
            .contains("injected post-rename directory sync failure"),
        "{error:#}"
    );
    let terminal = server.groups["desk"].terminal.audio.as_ref().unwrap();
    assert_eq!(
        terminal["operational_fault"],
        "PulseAudio playback underrun"
    );
    assert!(
        server.audio.contains_key(RESTART_KEY),
        "audio release is still due"
    );

    server.poll_controller_audio().unwrap();
    assert!(!server.audio.contains_key(RESTART_KEY));
    let recovery = server.recovery.status();
    let generation = recovery["generations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|generation| generation["request"] == request)
        .unwrap();
    assert_eq!(generation["audio"], format!("Retired({request})"));
}

#[cfg(target_os = "linux")]
fn shared_cut_waiting_with_old_root() -> (mbb::MbbFixture, [u64; 2]) {
    use crate::managed_audio::{Command as AudioCommand, Event as AudioEvent, Output};
    use std::num::NonZeroU64;

    let mut fixture = mbb::MbbFixture::new();
    let (running, candidate) = (fixture.running, fixture.candidate);
    let project = fixture.arm();
    let (output, events, commands) = Output::cpu_channel();
    let server = fixture.server();
    let revisions = ["A", "B"].map(|name| {
        server.persist(None, true).unwrap();
        server.owe_transactions(&[name.to_owned()].into());
        server.revision
    });
    server.audio.insert(
        RESTART_KEY.into(),
        controller_audio::Slot::test_group_candidate(output, &project, running, candidate),
    );
    let old = server.groups.get_mut("desk").unwrap();
    old.audio_started = true;
    old.worker.audio_hosted = true;
    let next = server.group_candidates.get_mut("desk").unwrap();
    next.audio_started = true;
    next.worker.audio_hosted = true;
    for request in [running, candidate] {
        server.recovery.bind_audio(RESTART_KEY, request, running);
        server.recovery.submit_audio(RESTART_KEY, request, running);
    }

    let request = NonZeroU64::new(candidate).unwrap();
    events.send(AudioEvent::CandidateReady(request)).unwrap();
    events.send(AudioEvent::ReserveReady(request)).unwrap();
    fixture.present_all();
    assert!(matches!(
        commands.try_recv().unwrap(),
        AudioCommand::RetireProducer(retiring) if retiring == request
    ));
    fixture.withdraw_running();
    events
        .send(AudioEvent::ProducerJoined {
            request,
            epoch: NonZeroU64::new(running).unwrap(),
        })
        .unwrap();
    let server = fixture.server();
    server.poll_controller_audio().unwrap();
    assert_eq!(
        server.audio[RESTART_KEY].test_view(),
        ("AwaitCut".to_owned(), running, candidate, true)
    );
    assert_eq!(server.groups["desk"].worker.ticket.request, running);
    assert_eq!(
        server.group_candidates["desk"].candidate_phase,
        Some(CandidatePhase::RetiringOld)
    );

    server
        .audio
        .get_mut(RESTART_KEY)
        .unwrap()
        .test_set_cut_deadline(Instant::now() - Duration::from_secs(1));
    (fixture, revisions)
}

#[cfg(target_os = "linux")]
#[test]
fn shared_cut_failure_with_old_root_present_detaches_candidate_audio() {
    use wlr_control::protocol::{Applied, AudioState, Event, ProblemCode, TransactionPhase};

    let (mut fixture, revisions) = shared_cut_waiting_with_old_root();
    let (running, candidate) = (fixture.running, fixture.candidate);
    let expected = ["A", "B"]
        .into_iter()
        .zip(revisions)
        .map(|(name, revision)| {
            (
                name.to_owned(),
                revision,
                TransactionPhase::Committed,
                None,
                Some(Applied::FirstFrame),
            )
        })
        .collect::<Vec<_>>();

    received_commands(&mut fixture.runtime.peer);
    let server = fixture.server();
    server.poll_controller_audio().unwrap();
    let old = &server.groups["desk"];
    assert!(old.stopping && !old.crashed && old.error.is_none());
    let commands = received_commands(&mut fixture.runtime.peer);

    // The CPU actor stays pending until the test supplies its join. Wait
    // only for the old root's exit, then poll its scope release and promotion.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        fixture.poll();
        if fixture.server().groups.get("desk").is_none_or(|group| {
            group.worker.ticket.request != running || group.worker.exit.is_some()
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "old root did not exit");
        std::thread::yield_now();
    }
    fixture.poll();
    fixture.poll();
    let terminal_events = |server: &Server| {
        server
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Transaction {
                    output,
                    revision,
                    phase,
                    code,
                    applied,
                    ..
                } if *phase != TransactionPhase::Offered => {
                    Some((output.clone(), *revision, *phase, *code, *applied))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(terminal_events(fixture.server()), expected);
    assert_eq!(commands, ["audio-detach"]);
    assert!(fixture.server().audio.contains_key(RESTART_KEY));
    assert!(fixture.server().groups["desk"].terminal.audio.is_none());
    let event_count = fixture.server().events.iter().count();
    for _ in 0..2 {
        fixture.poll();
        let server = fixture.server();
        assert_eq!(terminal_events(server), expected);
        assert_eq!(server.events.iter().count(), event_count);
        assert!(server.audio.contains_key(RESTART_KEY));
    }

    fixture
        .server()
        .audio
        .get_mut(RESTART_KEY)
        .unwrap()
        .test_actor_retired();
    let server = fixture.server();
    observe_audio_failure(server);
    assert!(!server.audio.contains_key(RESTART_KEY));
    assert_eq!(terminal_events(server), expected);
    assert_eq!(server.events.iter().count(), event_count);
    assert!(server.group_candidates.is_empty());
    let group = server.groups.get_mut("desk").unwrap();
    assert_eq!(group.worker.ticket.request, candidate);
    assert_eq!(group.worker.stage, Stage::Active);
    assert!(!group.stopping && !group.crashed && group.error.is_none());
    assert!(group.worker.owned.try_wait().unwrap().is_none());
    assert!(!group.worker.audio_hosted);
    assert!(group.terminal.audio_detached);
    assert_eq!(group.terminal.audio.as_ref().unwrap()["request"], candidate);
    assert!(group.members.iter().all(|member| {
        member.stage == MemberStage::Active && member.committed && member.actual_confirmed
    }));
    assert!(server.group_muted("desk"));
    assert!(desk_restart(server).is_none());
    let audio = server.group_audio_status("desk").unwrap();
    assert_eq!(audio.state, AudioState::Disabled);
    assert_eq!(audio.attempts, Some(1));
    assert_eq!(
        audio.reason.as_deref(),
        Some("audio-disabled-after-failures: visual-to-audio cut budget elapsed")
    );

    let status = server.wire_status(&mut super::super::control::WireCache::default());
    for output in members_of(&status) {
        assert_eq!(output.generation, Some(candidate));
        assert_eq!(output.stage, wlr_control::protocol::Stage::Active);
        let state = &server.state.outputs[&output.name];
        assert!(state.running && state.recovery_required.is_none());
        assert_eq!(state.confirmed.as_ref(), server.desired.get(&output.name));
        assert!(output.recovery.is_none());
        assert_eq!(
            server
                .output_sound_status(&output.name)
                .map(|sound| sound.state),
            Some(AudioState::Disabled)
        );
        let warning = output.last_failure.as_ref().unwrap();
        assert_eq!(warning.code, ProblemCode::AudioDisabledAfterFailures);
        assert!(
            warning
                .message
                .as_deref()
                .unwrap()
                .contains("visual-to-audio cut budget elapsed")
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn shared_cut_failure_with_unhealthy_candidate_root_fails_group() {
    use wlr_control::protocol::{Event, ProblemCode, RejectedCode, RestartState, TransactionPhase};

    let (mut fixture, revisions) = shared_cut_waiting_with_old_root();
    let request = fixture.candidate;
    fixture
        .runtime
        .peer
        .shutdown(std::net::Shutdown::Both)
        .unwrap();
    let server = fixture.server();
    let project = server.desired["A"].project.display().to_string();
    server.poll_controller_audio().unwrap();

    assert_eq!(desk_restart(server).unwrap().state, RestartState::Retiring);
    let candidate = &server.group_candidates["desk"];
    assert!(candidate.crashed && candidate.stopping);
    assert!(!candidate.terminal.audio_detached);
    let failure = candidate.error.as_ref().unwrap();
    assert_eq!(failure.code, ProblemCode::AudioFailed);
    assert_eq!(
        failure.message.as_deref(),
        Some("group audio failed: visual-to-audio cut budget elapsed")
    );
    assert!(!server.group_muted("desk"));

    server
        .audio
        .get_mut(RESTART_KEY)
        .unwrap()
        .test_actor_retired();
    observe_audio_failure(server);
    kill_root(server.group_candidates.get_mut("desk").unwrap());
    server.poll_group_candidates().unwrap();
    // Keep the retry clock ahead of the polls that drain the old root.
    let proved = Instant::now() + Duration::from_secs(10);
    server
        .test_extinguish(RESTART_KEY, request, proved)
        .unwrap();
    server.poll_group_candidates().unwrap();

    let old = &server.groups["desk"];
    assert!(old.stopping && !old.crashed && old.error.is_none());
    assert!(server.group_candidates.is_empty());
    for (name, revision) in ["A", "B"].into_iter().zip(revisions) {
        assert!(server.state.outputs[name].recovery_required.is_none());
        assert_eq!(server.rejections.owed(name), Some(revision));
    }
    let restart = desk_restart(server).unwrap();
    assert_eq!(restart.state, RestartState::Waiting);
    assert_eq!(restart.project, project);
    assert_eq!((restart.failures, restart.limit), (1, 5));
    assert_eq!(restart.retry_delay_ms, Some(1000));
    let retry_at = proved + Duration::from_secs(1);
    assert!(server.recovery.retry_due(RESTART_KEY, retry_at, true));

    fixture.poll_until("the old root retired", |server| {
        !server.groups.contains_key("desk")
    });
    let server = fixture.server();
    // The stand-in delegated directory cannot admit a new generation.
    server.restart_groups(retry_at).unwrap();
    assert!(server.groups.is_empty());
    assert_eq!(desk_restart(server).unwrap().state, RestartState::Blocked);

    let terminal = server.events.iter().filter_map(|event| match event {
        Event::Transaction {
            output,
            revision,
            phase,
            code,
            ..
        } if *phase != TransactionPhase::Offered => {
            Some((output.as_str(), *revision, *phase, *code))
        }
        _ => None,
    });
    let expected = ["A", "B"]
        .into_iter()
        .zip(revisions)
        .map(|(name, revision)| {
            (
                name,
                revision,
                TransactionPhase::Failed,
                Some(RejectedCode::ActivationFailed),
            )
        });
    assert!(
        terminal.eq(expected),
        "unexpected transaction events: {:?}",
        server.events
    );
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), None);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn shared_candidate_audio_timeout_releases_slot_on_clean_join() {
    use wlr_control::protocol::ProblemCode;

    let mut fixture = mbb::MbbFixture::new();
    fixture.arm();
    fixture.present_all();
    fixture.retire_running();

    // Keep testing the failed-generation cleanup path: a live control
    // channel would now let the candidate detach its audio and continue.
    fixture
        .runtime
        .peer
        .shutdown(std::net::Shutdown::Both)
        .unwrap();

    let request = fixture.candidate;
    let server = fixture.server();
    assert!(server.groups.is_empty());
    let candidate = server.group_candidates.get_mut("desk").unwrap();
    candidate.candidate_phase = Some(CandidatePhase::Confirming);
    candidate.audio_started = true;
    let (output, _events, _commands) = crate::managed_audio::Output::cpu_channel();
    let mut slot = controller_audio::Slot::test_initial(output, &candidate.owner.project, request);
    slot.test_set_cut_deadline(Instant::now() - Duration::from_secs(1));
    server.recovery.bind_audio(RESTART_KEY, request, request);
    server.recovery.submit_audio(RESTART_KEY, request, request);
    server.audio.insert(RESTART_KEY.into(), slot);

    server.poll_controller_audio().unwrap();
    let candidate = &server.group_candidates["desk"];
    assert!(candidate.crashed && candidate.stopping);
    let failure = candidate.error.as_ref().unwrap();
    assert_eq!(failure.code, ProblemCode::AudioFailed);
    assert_eq!(
        failure.message.as_deref(),
        Some("group audio failed: visual-to-audio cut budget elapsed")
    );
    assert!(candidate.terminal.audio.is_none());

    server
        .audio
        .get_mut(RESTART_KEY)
        .unwrap()
        .test_actor_retired();
    observe_audio_failure(server);
    assert!(!server.audio.contains_key(RESTART_KEY));
    let terminal = server.group_candidates["desk"]
        .terminal
        .audio
        .as_ref()
        .unwrap();
    assert_eq!(terminal["kind"], "actor-joined");
    assert_eq!(terminal["request"], request);
    assert_eq!(terminal["actor_epoch"], request);
    assert!(terminal["operational_fault"].is_null());
    let recovery = server.recovery.status();
    let generation = recovery["generations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|generation| generation["request"] == request)
        .unwrap();
    assert_eq!(generation["audio"], format!("Retired({request})"));
}

#[cfg(target_os = "linux")]
#[test]
fn apply_after_shared_audio_fault_is_not_refused_as_recovery_required() {
    let mut fixture = restart_fixture();
    let request = group_with_failing_audio(&mut fixture, true);
    observe_audio_failure(&mut fixture.base.server);
    retire_failed_group(&mut fixture, request);
    let server = &mut fixture.base.server;
    let assignments: Vec<_> = server
        .shared_desired
        .as_ref()
        .unwrap()
        .assignments()
        .to_vec();
    let result = run_accepted(server, apply_request(&assignments, None, None));
    if let Err(error) = &result {
        assert_ne!(
            code(server, error),
            wlr_control::protocol::ErrorCode::RecoveryRequired,
            "{error:#}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_after_failed_group_with_nothing_owned_is_a_clean_quiesce() {
    let mut fixture = restart_fixture();
    let request = group_with_failing_audio(&mut fixture, true);
    observe_audio_failure(&mut fixture.base.server);
    {
        let server = &mut fixture.base.server;
        kill_root(server.groups.get_mut("desk").unwrap());
        server.poll_groups().unwrap();
    }
    // The failed root's control channel is closed: a service stop now must
    // not write to it (formerly `manager shutdown: Broken pipe`).
    fixture.peer = UnixStream::pair().unwrap().0;
    fixture
        .base
        .server
        .stop_group_roots()
        .expect("stop of a failed group root does not write to its closed channel");
    // Still retiring: something is owned, ExecStop is not certified yet.
    assert!(fixture.base.server.shared_quiesce_state().is_err());
    let server = &mut fixture.base.server;
    let now = Instant::now();
    server.test_extinguish(RESTART_KEY, request, now).unwrap();
    server.poll_groups().unwrap();
    assert!(server.groups.is_empty());
    // Exhausted limit and a stale manager error: nothing left to retire.
    for failure in 2..=5u64 {
        server
            .recovery
            .test_retired(RESTART_KEY, now + Duration::from_secs(failure));
    }
    server.last_error = Some(wlr_control::protocol::Problem::new(
        wlr_control::protocol::ProblemCode::InternalError,
        "earlier group failure",
    ));
    let directory = server.directory.clone();
    server.service_epoch = Some(
        super::super::service_recovery::synthetic_bootstrap(&server.store, &directory, 100)
            .unwrap(),
    );
    server.persist(None, server.runtime_active()).unwrap();
    assert!(server.owns_nothing());
    let saved = server
        .shared_quiesce_state()
        .expect("failed group with nothing owned quiesces");
    let (stream, _requester) = UnixStream::pair().unwrap();
    server.quiesce = Some(Quiesce {
        id: 1,
        stream,
        saved: saved.clone(),
        from_revision: server.revision,
    });
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .expect("clean service stop");
    let actual: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    let saved = saved.unwrap();
    assert_eq!(actual["runtime_active"], false);
    assert_eq!(actual["revision"], saved["revision"].as_u64().unwrap() + 1);
    for key in ["desired", "enabled"] {
        assert_eq!(actual[key], saved[key], "{key} preserved");
    }
}

// Decision `groups/exhausted-sound-failures-start-silent`: a group whose sound keeps failing runs without sound, and the
// next explicit user action brings the sound back.

/// A retired group after one sound failure, waiting for its restart: nothing
/// is owned, no member needs recovery. Returns the proof time.
#[cfg(target_os = "linux")]
fn retired_after_sound_failure(fixture: &mut RuntimeFixture) -> Instant {
    let request = group_with_failing_audio(fixture, true);
    observe_audio_failure(&mut fixture.base.server);
    retire_failed_group(fixture, request)
}

/// Deliver a compositor watch snapshot after a root releases its tickets.
#[cfg(target_os = "linux")]
fn poll_member_outputs(server: &mut Server) {
    use wlr_platform::{
        OutputDescription, OutputTransform, OutputsSnapshot, ScaleSource, WatchedOutputs,
    };

    server.output_source.watch_snapshot = Some(OutputsSnapshot {
        revision: server.output_source.watch_revision + 1,
        outputs: WatchedOutputs::Connected(
            ["A", "B"]
                .into_iter()
                .map(|name| OutputDescription {
                    name: name.into(),
                    description: None,
                    make: None,
                    model: None,
                    logical: None,
                    physical: None,
                    scale: 1.0,
                    scale_source: ScaleSource::Integer,
                    refresh_mhz: None,
                    transform: OutputTransform::Normal,
                })
                .collect(),
        ),
    });
    server.poll_outputs().unwrap();
    for name in ["A", "B"] {
        assert_eq!(server.seen_outputs.connected(name), Some(true));
        assert_eq!(
            server.state.outputs[name].connection,
            crate::manager::Connection::Absent,
            "the watch does not supply a worker binding"
        );
    }
}

/// The group is muted as after the fallback launch (state set directly: the
/// CPU capability refuses a real launch).
#[cfg(target_os = "linux")]
fn mute(server: &mut Server) {
    server.group_audio.insert(
        "desk".into(),
        GroupAudioHealth {
            silenced: Some((5, "PulseAudio playback underrun".into())),
            ..GroupAudioHealth::default()
        },
    );
    assert!(server.group_muted("desk"));
}

/// Applies the edited assignments of the process containing A through the
/// negotiated control command. The manager plans their next processes.
#[cfg(target_os = "linux")]
fn change_members(server: &mut Server, change: impl Fn(&mut Value)) -> Result<()> {
    let desired = server.desired_edit();
    let members = &desired
        .group_of("A")
        .expect("A has a planned Shared process")
        .members;
    let mut assignments = Vec::new();
    for member in members {
        let mut value = desired.assignments[member].value()?;
        change(&mut value);
        let document =
            json!({"version": crate::config::document_version(), "assignments": [value]});
        assignments.extend(Config::parse(&serde_json::to_vec(&document)?)?.assignments);
    }
    run_accepted(server, apply_request(&assignments, None, None)).map(drop)
}

#[cfg(target_os = "linux")]
fn planned_group(server: &Server, outputs: &[&str]) -> String {
    let desired = server.desired_edit();
    let group = desired
        .group_of(outputs[0])
        .expect("outputs have a planned Shared process");
    assert_eq!(
        group.members.iter().map(String::as_str).collect::<Vec<_>>(),
        outputs
    );
    group.id.clone()
}

#[cfg(target_os = "linux")]
#[test]
fn shared_sound_failures_exhaust_into_one_launch_without_sound() {
    use wlr_control::protocol::RestartState;
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let proved = retired_after_sound_failure(&mut fixture);
    let server = &mut fixture.base.server;
    for failure in 2..=5u64 {
        server
            .recovery
            .test_retired(RESTART_KEY, proved + Duration::from_secs(failure));
    }
    assert!(server.recovery.exhausted(RESTART_KEY));
    let desired = server.shared_desired.clone();
    // Not qualified to launch: nothing changes yet.
    server.restart_groups(Instant::now()).unwrap();
    assert!(!server.group_muted("desk"));
    server.recovery.test_capability(&root);
    server.restart_groups(Instant::now()).unwrap();
    assert!(server.group_muted("desk"), "one launch without sound");
    assert!(
        !server.recovery.exhausted(RESTART_KEY),
        "the launch continued the episode"
    );
    // The CPU capability refuses its kernel admission: an ordinary blocked
    // restart, never a second launch without sound.
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert_eq!(
        process_restart(&status, "A").unwrap().state,
        RestartState::Blocked
    );
    // The muted launch hands the worker no volume; desired is not changed.
    assert_eq!(server.shared_desired, desired);
}

#[cfg(target_os = "linux")]
#[test]
fn shared_failure_without_sound_and_mixed_failures_take_the_ordinary_path() {
    // A failure that is not the sound's: the exhausted limit stays.
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let group = fixture.group.take().unwrap();
    let proved = crash_and_retire(&mut fixture, group);
    let server = &mut fixture.base.server;
    for failure in 2..=5u64 {
        server
            .recovery
            .test_retired(RESTART_KEY, proved + Duration::from_secs(failure));
    }
    server.group_audio.get_mut("desk").unwrap().audio_failures = 4;
    server.recovery.test_capability(&root);
    server.restart_groups(Instant::now()).unwrap();
    assert!(!server.group_muted("desk"));
    assert!(server.recovery.exhausted(RESTART_KEY));

    // Muted already: a later exhaustion, sound failures or not, does not
    // mute again; it stays exhausted until the user acts.
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let proved = retired_after_sound_failure(&mut fixture);
    let server = &mut fixture.base.server;
    for failure in 2..=5u64 {
        server
            .recovery
            .test_retired(RESTART_KEY, proved + Duration::from_secs(failure));
    }
    server.group_audio.get_mut("desk").unwrap().silenced = Some((5, "earlier".into()));
    server.recovery.test_capability(&root);
    server.restart_groups(Instant::now()).unwrap();
    assert!(server.recovery.exhausted(RESTART_KEY));
    assert!(server.groups.is_empty());
}

/// A running muted group: a new generation after the retired sound failure.
/// Returns its root request.
#[cfg(target_os = "linux")]
fn running_muted_group(fixture: &mut RuntimeFixture) -> u64 {
    let group = fixture.group.as_ref().unwrap();
    let specification = group.specification.clone();
    let owner = group.owner.clone();
    let proved = retired_after_sound_failure(fixture);
    // The episode as the fallback launch leaves it (decision `groups/exhausted-sound-failures-start-silent`).
    let recovery = &mut fixture.base.server.recovery;
    for failure in 2..=5u64 {
        recovery.test_retired(RESTART_KEY, proved + Duration::from_secs(failure));
    }
    assert!(recovery.restart_without_audio(RESTART_KEY));
    let muted = synthetic_restarted_group(fixture, &specification, &owner);
    let request = muted.worker.ticket.request;
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), muted);
    mute(server);
    request
}

#[cfg(target_os = "linux")]
#[test]
fn shared_group_without_sound_is_active_with_a_coded_warning() {
    use wlr_control::protocol::{RestartState, Stage as WireStage};
    let mut fixture = restart_fixture();
    running_muted_group(&mut fixture);
    let server = &mut fixture.base.server;
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    // The coded warning of the former group entry is the restart record of
    // the members' Shared process (decision `protocol/v2-without-groups`).
    let restart = desk_restart(server).unwrap();
    assert_eq!(restart.state, RestartState::Restarted);
    assert_eq!((restart.failures, restart.limit), (5, 5));
    let problem = restart.reason.as_ref().unwrap();
    assert_eq!(
        problem.code,
        wlr_control::protocol::ProblemCode::AudioDisabledAfterFailures
    );
    let reason = problem.message.as_deref().unwrap();
    assert!(reason.starts_with("5 sound failures; last: "), "{reason}");
    assert!(reason.contains("PulseAudio playback underrun"), "{reason}");
    // Members keep their running stage; nothing asks for recovery.
    assert!(members_of(&status).iter().all(|member| !matches!(
        member.stage,
        WireStage::RecoveryRequired | WireStage::Stopped
    ) && member.recovery.is_none()));
    assert!(server.last_error.is_none());
    // The same status through the wire types the GUI parses: no new field.
    let member = output_of(&status, "A");
    let wire = serde_json::to_value(member).unwrap();
    let parsed: wlr_control::protocol::OutputStatus = serde_json::from_value(wire).unwrap();
    assert_eq!(&parsed, member);
}

#[cfg(target_os = "linux")]
#[test]
fn sound_returns_on_apply() {
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    retired_after_sound_failure(&mut fixture);
    let server = &mut fixture.base.server;
    server.recovery.test_capability(&root);
    mute(server);
    let _ = change_members(server, |_| {});
    assert!(!server.group_muted("desk"));
}

#[cfg(target_os = "linux")]
#[test]
fn sound_returns_on_another_wallpaper() {
    use super::transitions::seam;

    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let other = fixture.base.scene_assignment("C").project;
    retired_after_sound_failure(&mut fixture);
    let server = &mut fixture.base.server;
    poll_member_outputs(server);
    server.recovery.test_capability(&root);
    mute(server);
    seam::assume_group_launches(true);
    change_members(server, |assignment| {
        assignment["project"] = json!(other);
    })
    .expect("the wallpaper change is accepted");
    let id = planned_group(server, &["A", "B"]);
    assert_eq!(id, "desk");
    assert_eq!(seam::launches().as_slice(), std::slice::from_ref(&id));
    assert!(!server.group_muted(&id));
    assert!(
        server
            .shared_desired
            .as_ref()
            .unwrap()
            .assignments()
            .iter()
            .all(|assignment| assignment.project == other)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sound_returns_on_a_volume_change() {
    use super::transitions::seam;

    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    retired_after_sound_failure(&mut fixture);
    let server = &mut fixture.base.server;
    poll_member_outputs(server);
    server.recovery.test_capability(&root);
    mute(server);
    seam::assume_group_launches(true);
    // The wallpaper's sound changes; its outputs launch again with it.
    let member = server.desired["A"].clone();
    let key = server
        .wallpaper_key_of("A")
        .expect("the group wallpaper has a key")
        .to_owned();
    run_accepted(
        server,
        Request::SetWallpaperAudio {
            wallpaper: key,
            audio: wlr_control::protocol::WallpaperAudio {
                volume: Some(40),
                ..Default::default()
            },
            expected_audio: None,
        },
    )
    .expect("the volume change is accepted");
    let id = planned_group(server, &["A", "B"]);
    assert_eq!(id, "desk");
    assert_eq!(seam::launches().as_slice(), std::slice::from_ref(&id));
    assert!(!server.group_muted(&id));
    assert_eq!(server.wallpaper_audio_for(&member).volume, 40);
}

#[cfg(target_os = "linux")]
#[test]
fn sound_returns_on_start() {
    // A stopped muted group: Start launches it with sound.
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    retired_after_sound_failure(&mut fixture);
    let server = &mut fixture.base.server;
    server.recovery.test_capability(&root);
    mute(server);
    let revision = server.revision;
    let _ = run_accepted(server, Request::Start { outputs: None });
    assert!(server.revision > revision, "start was accepted");
    assert!(!server.group_muted("desk"));

    // A running muted group: Start retires it (a stop, not a failure) and
    // starts it again with sound once it is gone.
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let request = running_muted_group(&mut fixture);
    let server = &mut fixture.base.server;
    server.recovery.test_capability(&root);
    run_accepted(server, Request::Start { outputs: None })
        .expect("start of a running group needs no new generation offer");
    assert!(!server.group_muted("desk"), "sound requested again");
    // Phase B: the muted generation retires with the ordinary member stop
    // (no failure) and the new one is owed by the manager (decision `groups/running-change-internal-action`).
    let group = &server.groups["desk"];
    assert!(!group.crashed && group.error.is_none());
    assert!(group.members.iter().all(|member| member.stop_requested));
    let owed = crate::manager_runtime::group_runtime::Launch::Group("desk".into());
    assert!(server.launches.contains(&owed));
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert!(
        output_of(&status, "A").recovery.is_none(),
        "a user restart is no fault"
    );
    // While the muted generation retires nothing is launched.
    server.restart_groups(Instant::now()).unwrap();
    server.launch_owed(false).unwrap();
    assert!(server.launches.contains(&owed));
    // Retired: the owed launch starts the group with sound. This CPU
    // capability refuses its kernel admission, reported as a failed launch.
    // The retirement as poll_groups completes it: root gone, members
    // released, then the scope proof (which reaps the quarantined root).
    let mut group = server.groups.remove("desk").unwrap();
    kill_root(&mut group);
    server.quarantine.push(group.worker);
    for output in ["A", "B"] {
        let _ = server.state.cancel(output);
        server.state.recovered(output).unwrap();
    }
    server
        .test_extinguish(RESTART_KEY, request, Instant::now())
        .unwrap();
    assert!(server.quarantine.is_empty(), "retired root reaped");
    server.launch_owed(false).unwrap();
    assert!(!server.launches.contains(&owed), "launch consumed");
    assert!(!server.group_audio.contains_key("desk"));
    assert!(
        server.state.outputs["A"]
            .last_failure
            .as_ref()
            .and_then(|problem| problem.message.as_deref())
            .is_some_and(|error| error.contains("launch of Shared group desk")),
        "{:?}",
        server.state.outputs["A"].last_failure
    );
}

#[cfg(target_os = "linux")]
#[path = "shared_phase_b.rs"]
mod phase_b;

#[cfg(target_os = "linux")]
#[path = "shared_mbb.rs"]
mod mbb;

#[cfg(target_os = "linux")]
#[path = "shared_mbb_transitions.rs"]
mod mbb_transitions;

#[cfg(target_os = "linux")]
#[path = "topology_detach.rs"]
mod topology_detach;

#[cfg(target_os = "linux")]
#[path = "launch_storm.rs"]
mod launch_storm;

#[cfg(target_os = "linux")]
#[path = "topology_command.rs"]
mod topology_command;
#[path = "transaction_per_output.rs"]
mod transaction_per_output;

#[path = "output_sets.rs"]
mod output_sets;

/// Live incident 2026-11-20 (decision `groups/recover-while-tearing-down-deferred`): a running group failed, both
/// members were `recovery-required`, and `recover` was refused with
/// `recovery-required` ("still retiring") until `systemctl restart`. Now
/// recover is accepted while the group retires: the launch is owed and starts
/// once the old generation is extinct, with a fresh restart episode.
#[cfg(target_os = "linux")]
#[test]
fn shared_recover_is_accepted_while_a_failed_group_retires_and_then_launches() {
    use crate::manager_runtime::group_runtime::Launch;
    let mut fixture = restart_fixture();
    let root = fixture.base.root.clone();
    let mut group = fixture.group.take().unwrap();
    let request = group.worker.ticket.request;
    kill_root(&mut group);
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), group);
    server.poll_groups().unwrap();
    server.recovery.test_capability(&root);
    let owner = server.groups["desk"].owner.output.clone();
    assert!(server.groups["desk"].crashed && server.groups["desk"].stopping);
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    assert_eq!(
        process_restart(&status, "A").unwrap().state,
        wlr_control::protocol::RestartState::Retiring
    );
    // Decision `groups/auto-restart-outputs-failed`: the automatic restart owns the failure, so the members
    // are `failed`, not `recovery-required`, while it retires and waits.
    assert!(
        status
            .outputs
            .iter()
            .filter(|output| output.name == "A" || output.name == "B")
            .all(|output| output.stage == wlr_control::protocol::Stage::Failed),
        "{:?}",
        status.outputs
    );

    let revision = server.revision;
    run_accepted(server, Request::Recover { outputs: None })
        .expect("recover of a retiring group is accepted");
    assert!(server.revision > revision, "recover intent was saved");
    assert!(server.launches.contains(&Launch::Group("desk".into())));
    assert!(
        server
            .state
            .outputs
            .values()
            .all(|output| output.recovery_required.is_none()),
        "recover clears the members' recovery requirement"
    );
    // The old generation still holds the group: nothing launches yet.
    server.launch_owed(false).unwrap();
    assert!(server.launches.contains(&Launch::Group("desk".into())));
    assert!(server.last_error.is_none());

    // The old root and its scope are gone: the owed launch starts (here it
    // stops at the CPU kernel admission, recorded like any failed launch).
    let retired = server.groups.remove("desk").unwrap();
    server
        .test_extinguish(RESTART_KEY, request, Instant::now())
        .unwrap();
    for member in &retired.members {
        server.state.cancel(&member.expected.address.output);
        server
            .state
            .group_member_unbound(&member.expected.address.output)
            .unwrap();
    }
    server.audio.remove(&owner);
    server.launch_owed(false).unwrap();
    assert!(server.launches.is_empty(), "the launch was attempted");
    assert!(
        server.groups.contains_key("desk")
            || server.state.outputs["A"]
                .last_failure
                .as_ref()
                .and_then(|problem| problem.message.as_deref())
                .is_some_and(|error| error.contains("launch of Shared group desk")),
        "{:?}",
        server.state.outputs["A"].last_failure
    );
}

/// Live incident 2026-11-20 (decision `groups/recover-while-tearing-down-deferred`): a launched group whose root
/// failed before its first frame and exited cleanly retired without a
/// restart episode, so status showed a stopped group without any error
/// while the user still wanted it. The failure is now a blocked episode:
/// the group shows the fault and `manager recover`.
#[cfg(target_os = "linux")]
#[test]
fn shared_failure_before_the_first_frame_without_an_episode_is_visible() {
    use wlr_control::protocol::{RestartState, Stage as WireStage};
    let mut fixture = restart_fixture();
    let mut group = fixture.group.take().unwrap();
    group.worker.stage = Stage::Preparing;
    let server = &mut fixture.base.server;
    // A launch starts a fresh episode: there is none to block.
    server.recovery.change_intent(RESTART_KEY).unwrap();
    let reason = "assignment 0 (output \"A\"): unknown config field \"properties\"";
    server.fail_group(&mut group, reason.into(), None).unwrap();
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    let restart = process_restart(&status, "A").expect("visible restart state");
    assert_eq!(restart.state, RestartState::Blocked);
    assert_eq!(
        restart
            .reason
            .as_ref()
            .and_then(|problem| problem.message.as_deref()),
        Some(reason)
    );
    // No generation runs (the root is not in `groups`): fault and action
    // show on every output of the process, the fault with the action first
    // in `recovery`, the process's error in `last_failure`.
    for member in members_of(&status) {
        let error = member
            .recovery
            .as_ref()
            .and_then(|problem| problem.message.as_deref())
            .expect("group fault");
        assert!(error.contains("manager recover"), "{error}");
        assert!(error.contains("unknown config field"), "{error}");
        let failure = member
            .last_failure
            .as_ref()
            .and_then(|problem| problem.message.as_deref())
            .expect("process error");
        assert!(failure.contains("unknown config field"), "{failure}");
        assert_eq!(member.stage, WireStage::RecoveryRequired, "{}", member.name);
    }
}

/// Every command name the peer of a worker has received so far.
#[cfg(target_os = "linux")]
fn received_commands(peer: &mut UnixStream) -> Vec<String> {
    use std::io::Read;
    peer.set_nonblocking(true).unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        match peer.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => bytes.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("reading worker commands: {error}"),
        }
    }
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            serde_json::from_slice::<Value>(line).unwrap()["command"]
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}

/// Live incident 2026-11-20 (decision `groups/sound-failure-keeps-picture`): a sound failure of a running
/// group (`audio timeout: opening playback stream`) stopped its root, so the
/// picture died every time the sound did. Now the root is told to detach the
/// sound and keeps running; the group shows `audio-disabled-after-failures`
/// and `audio.state: disabled`, nothing restarts and no member needs recovery.
#[cfg(target_os = "linux")]
#[test]
fn a_sound_failure_of_a_running_group_keeps_the_picture() {
    use wlr_control::protocol::AudioState;
    let mut fixture = restart_fixture();
    let group = fixture.group.take().unwrap();
    let request = group.worker.ticket.request;
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), group);
    let owner = server.groups["desk"].owner.output.clone();
    let owned = server
        .fail_group_audio(&owner, "audio timeout: opening playback stream")
        .unwrap();
    assert_eq!(owned, Some(true), "not a manager-wide error");
    let group = server.groups.get_mut("desk").unwrap();
    assert!(!group.crashed && !group.stopping && group.error.is_none());
    assert_eq!(
        group.worker.ticket.request, request,
        "the same generation runs"
    );
    assert!(
        group.worker.owned.try_wait().unwrap().is_none(),
        "root alive"
    );
    assert!(group.terminal.audio_detached);
    assert!(server.last_error.is_none());
    assert!(
        server
            .state
            .outputs
            .values()
            .all(|output| output.recovery_required.is_none())
    );
    assert_eq!(
        received_commands(&mut fixture.peer),
        ["audio-detach"],
        "the root drops the hosted clock and keeps presenting"
    );
    let server = &mut fixture.base.server;
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    let desk = output_of(&status, "A");
    assert!(process_restart(&status, "A").is_none(), "nothing restarts");
    assert!(
        desk.audio
            .as_ref()
            .is_none_or(|audio| audio.analysis_state.is_some())
    );
    let audio = server.output_sound_status("A").expect("group sound status");
    assert_eq!(audio.state, AudioState::Disabled);
    assert_eq!(audio.attempts, Some(1));
    assert!(
        audio
            .reason
            .as_deref()
            .unwrap()
            .contains("opening playback stream"),
        "{audio:?}"
    );
    for output in members_of(&status) {
        assert_eq!(
            server
                .output_sound_status(&output.name)
                .map(|sound| sound.state),
            Some(AudioState::Disabled),
            "{}",
            output.name
        );
        assert_ne!(output.stage, wlr_control::protocol::Stage::RecoveryRequired);
    }
    let legacy = server.status().unwrap();
    assert_eq!(
        legacy["groups"][0]["audio"]["state"], "disabled",
        "{legacy}"
    );
    // The automatic restart never fires for it.
    server
        .restart_groups(Instant::now() + Duration::from_secs(3600))
        .unwrap();
    assert_eq!(server.groups["desk"].worker.ticket.request, request);
}

/// Decision `groups/sound-failure-keeps-picture` on the real poll path: the actor's Fault (and its joined
/// operational fault) of a running group's sound releases the audio slot,
/// while the root keeps running without sound.
#[cfg(target_os = "linux")]
#[test]
fn shared_audio_fault_of_a_running_group_releases_the_sound_and_keeps_the_root() {
    for event in [true, false] {
        let mut fixture = restart_fixture();
        let request = group_with_detachable_failing_audio(&mut fixture, event);
        let server = &mut fixture.base.server;
        observe_audio_failure(server);
        let group = &server.groups["desk"];
        assert!(!group.crashed && !group.stopping, "event={event}");
        assert_eq!(group.worker.ticket.request, request);
        assert!(server.group_muted("desk"));
        assert!(server.last_error.is_none(), "event={event}");
        assert!(!server.recovery.auto_restarting(RESTART_KEY));
        assert_eq!(received_commands(&mut fixture.peer), ["audio-detach"]);
    }
}

/// A member's applied spacing reported by the group root over the real event
/// stream reaches that member and its status output only, and is forgotten
/// with the member's surface (decision `groups/frame-interval-protocol-message`).
#[test]
fn shared_runtime_member_frame_interval_reaches_the_member_status() {
    let mut fixture = RuntimeFixture::new();
    fixture.bind_and_prepare(0);
    let group = fixture.group.as_ref().unwrap();
    let root = group.worker.ticket.request;
    let address = group.members[0].expected.address.clone();
    let message = Message::Member {
        address: address.clone(),
        event: MemberEvent::FrameInterval {
            interval_ns: 13_888_792,
        },
    };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    send(
        &mut fixture.peer,
        &json!({"event":"shared-member","request":root,"message":message}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.group.as_ref().unwrap().members[0]
        .applied_interval
        .is_none()
    {
        assert!(Instant::now() < deadline, "frame interval not observed");
        fixture.advance().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    let group = fixture.group.take().unwrap();
    assert_eq!(
        group.members[0].applied_interval,
        Some(Duration::from_nanos(13_888_792))
    );
    assert_eq!(group.members[1].applied_interval, None, "sibling untouched");
    fixture.base.server.groups.insert("desk".into(), group);
    let server = &fixture.base.server;
    assert_eq!(
        server.group_member_interval("A"),
        Some(Duration::from_nanos(13_888_792))
    );
    assert_eq!(server.group_member_interval("B"), None);
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    let output = |name: &str| {
        status
            .outputs
            .iter()
            .find(|output| output.name == name)
            .unwrap()
    };
    let a = output("A");
    assert!(
        (a.applied_interval_ms.unwrap() - 13.888_792).abs() < 1e-9,
        "{a:?}"
    );
    assert!((a.applied_hz.unwrap() - 72.000_5).abs() < 1e-3, "{a:?}");
    assert_eq!(output("B").applied_interval_ms, None);
    fixture.group = fixture.base.server.groups.remove("desk");

    send(
        &mut fixture.peer,
        &json!({"event":"shared-member-unbound","request":root,"output":address.output,
            "member_request":address.ticket.request,
            "member_connection":address.ticket.connection}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.group.as_ref().unwrap().members[0]
        .applied_interval
        .is_some()
    {
        assert!(Instant::now() < deadline, "unbound event not observed");
        fixture.advance().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The frame rate the root measured on one output of a Shared process reaches
/// that output's status only, not its peer's: it is the output's own (decision
/// `protocol/status-frame-stats`). It is forgotten with the member's surface.
#[test]
fn shared_runtime_member_frame_stats_reach_only_that_output() {
    use wlr_control::protocol::{FrameSource, FrameStats};
    let mut fixture = RuntimeFixture::new();
    fixture.bind_and_prepare(0);
    let group = fixture.group.as_ref().unwrap();
    let root = group.worker.ticket.request;
    let address = group.members[0].expected.address.clone();
    let message = Message::Member {
        address: address.clone(),
        event: MemberEvent::FrameStats(wlr_platform::FrameStats {
            fps_tenths: 1440,
            discarded_tenths: Some(0),
            source: wlr_platform::FrameSource::Presentation,
        }),
    };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    send(
        &mut fixture.peer,
        &json!({"event":"shared-member","request":root,"message":message}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.group.as_ref().unwrap().members[0]
        .frame_stats
        .is_none()
    {
        assert!(Instant::now() < deadline, "frame stats not observed");
        fixture.advance().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    let group = fixture.group.take().unwrap();
    assert_eq!(group.members[1].frame_stats, None, "sibling untouched");
    fixture.base.server.groups.insert("desk".into(), group);
    let status = fixture
        .base
        .server
        .wire_status(&mut super::super::control::WireCache::default());
    let output = |name: &str| {
        status
            .outputs
            .iter()
            .find(|output| output.name == name)
            .unwrap()
    };
    assert_eq!(
        output("A").frames,
        Some(FrameStats {
            fps: 144.0,
            discarded_fps: Some(0.0),
            source: FrameSource::Presentation,
        })
    );
    assert_eq!(output("B").frames, None);
    fixture.group = fixture.base.server.groups.remove("desk");

    send(
        &mut fixture.peer,
        &json!({"event":"shared-member-unbound","request":root,"output":address.output,
            "member_request":address.ticket.request,
            "member_connection":address.ticket.connection}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.group.as_ref().unwrap().members[0]
        .frame_stats
        .is_some()
    {
        assert!(Instant::now() < deadline, "unbound event not observed");
        fixture.advance().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn shared_runtime_member_frame_stats_publish_without_writing_store() {
    use super::super::control::{Hub, Publisher, initial_snapshot};
    use wlr_control::protocol::{FrameSource, FrameStats};

    let mut fixture = RuntimeFixture::new();
    fixture.activate_first();
    let group = fixture.group.take().unwrap();
    let root = group.worker.ticket.request;
    let address = group.members[0].expected.address.clone();
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), group);
    let revision = server.revision;
    let saved = server.store.read().unwrap().unwrap();
    let hub = Arc::new(Hub::new(initial_snapshot(server)));
    let mut publisher = Publisher::new(Arc::clone(&hub));

    for (fps_tenths, fps) in [(300, 30.0), (599, 59.9), (1440, 144.0)] {
        let message = Message::Member {
            address: address.clone(),
            event: MemberEvent::FrameStats(wlr_platform::FrameStats {
                fps_tenths,
                discarded_tenths: Some(0),
                source: wlr_platform::FrameSource::Presentation,
            }),
        };
        let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
        send(
            &mut fixture.peer,
            &json!({"event":"shared-member","request":root,"message":message}),
        )
        .unwrap();
        server.poll_groups().unwrap();
        publisher.publish(server);

        let (_, status) = hub.latest();
        assert_eq!(
            output_of(&status, "A").frames,
            Some(FrameStats {
                fps,
                discarded_fps: Some(0.0),
                source: FrameSource::Presentation,
            }),
            "published FPS report for A"
        );
        assert_eq!(server.revision, revision, "Store revision after {fps} FPS");
        assert_eq!(
            server.store.read().unwrap().unwrap(),
            saved,
            "manager.json bytes after {fps} FPS"
        );
    }

    // A member lifecycle event on the same stream still drives a Store write.
    let message = Message::Member {
        address,
        event: MemberEvent::VisualState {
            binding: binding(2),
            sequence: 2,
        },
    };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    send(
        &mut fixture.peer,
        &json!({"event":"shared-member","request":root,"message":message}),
    )
    .unwrap();
    server.poll_groups().unwrap();
    assert!(!server.state.outputs["A"].running, "member is rebinding");
    assert_eq!(server.revision, revision + 1, "rebinding writes the Store");
}

/// A fresh manager has no state for an output it never saw. `apply` of a new
/// Shared group registers its member outputs as the startup import does, so
/// the launch reaches the spawn instead of failing on `unknown output`
/// (decision `shared/apply-registers-group-outputs`).
#[cfg(target_os = "linux")]
#[test]
fn shared_apply_on_a_fresh_manager_launches_like_the_import() {
    let mut fixture = super::super::tests::Fixture::new();
    let root = fixture.root.clone();
    let a = fixture.assignment("A");
    let mut b = a.clone();
    b.output = "B".into();
    let server = &mut fixture.server;
    assert!(server.state.outputs.is_empty(), "a fresh manager");
    server.recovery.test_capability(&root);
    // The accepted apply of A and B as the command core takes it once the
    // plan puts both in one Shared process (K2 plans it over the protocol).
    let next = crate::manager_runtime::group_edit::Desired {
        assignments: [("A".to_owned(), a), ("B".to_owned(), b)].into(),
        groups: vec![crate::manager_runtime::group_edit::GroupEntry {
            id: "desk".into(),
            members: vec!["A".into(), "B".into()],
        }],
    };
    let touched: BTreeSet<String> = ["A", "B"].map(String::from).into();
    server
        .check_transition(
            crate::manager_runtime::Activation::Apply,
            &next,
            &touched,
            &Default::default(),
        )
        .expect("the plan's group passes the pre-offer checks");
    let result = server.commit_desired(
        &next,
        touched.clone(),
        &crate::manager_runtime::group_runtime::Intent {
            touched,
            start: true,
        },
    );
    assert!(server.revision > 0, "apply was accepted: {result:?}");
    let error = result.err().map(|error| format!("{error:#}"));
    assert!(
        error
            .as_deref()
            .is_none_or(|error| !error.contains("unknown output")),
        "{error:?}"
    );
    for name in ["A", "B"] {
        let output = server
            .state
            .outputs
            .get(name)
            .expect("registered member output");
        assert_eq!(
            output.connection,
            crate::manager::Connection::Unknown,
            "member output {name} waits for its compositor binding"
        );
        // Check that launch made it past the member lookup.
        assert!(
            output
                .last_failure
                .as_ref()
                .and_then(|problem| problem.message.as_deref())
                .is_none_or(|error| !error.contains("unknown output")),
            "member output {name} failed: {:?}",
            output.last_failure
        );
    }
    fixture.server.quarantine.extend(
        std::mem::take(&mut fixture.server.groups)
            .into_values()
            .map(|group| group.worker),
    );
}

/// Live 2026-11-23 13:34 (train H) on the CPU fixture: a Shared group of two
/// outputs whose sound plays, its clean root receipts already in the stream
/// before the quiesce is accepted. The certificate follows at once: neither
/// that ordering nor the group's sound holds the reply back (the live delay
/// was the durable save, decision `manager/quiesce-budget-unit-stop-window`).
#[cfg(target_os = "linux")]
#[test]
fn shared_execstop_quiesce_with_group_audio_certifies_clean_stop() {
    let mut fixture = RuntimeFixture::new();
    let output = fixture.group.as_ref().unwrap().owner.output.clone();
    {
        let group = fixture.group.as_mut().unwrap();
        group.audio_started = true;
        group.audio_permitted = true;
    }
    let request = fixture.group.as_ref().unwrap().worker.ticket.request;
    let (mut actor, _events, _commands) = crate::managed_audio::Output::cpu_channel();
    actor.cpu_retirement(None);
    let project = fixture.group.as_ref().unwrap().owner.project.clone();
    fixture.base.server.audio.insert(
        output.clone(),
        super::super::controller_audio::Slot::test_live(actor, &project, None, request),
    );
    let root = send_clean_root_receipts(&mut fixture);
    let saved = accept_shared_quiesce(&mut fixture);
    fixture.base.server.observe_group_scope(
        &output,
        root,
        json!({"kind":"clean-scope-retired","request":root,"output":output,
            "scope":{"epoch":"synthetic"},"clean_receipt":true,
            "root_exit":{"kind":"exit-code","code":0}}),
    );
    let began = Instant::now();
    let result = fixture
        .base
        .server
        .terminate(None, &wlr_platform::StopToken::default());
    let elapsed = began.elapsed();
    result.unwrap();
    assert!(elapsed < SHUTDOWN_GRACE, "{elapsed:?}");
    let server = &fixture.base.server;
    let actual: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(actual["runtime_active"], false);
    assert_eq!(actual["revision"], saved["revision"].as_u64().unwrap() + 1);
}

/// A Shared root that does not retire after its stop, polled by the
/// manager under the stop deadline `group.stop()` armed. Polls end once
/// `done` holds; a poll error may only report the root's unclean
/// retirement.
#[cfg(target_os = "linux")]
fn poll_stopped_root(server: &mut Server, what: &str, done: impl Fn(&Server) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Err(error) = server.poll() {
            let error = format!("{error:#}");
            assert!(
                error.contains("group process closed without actual source/cleanup receipts")
                    || error.contains("group root exited with primary failure"),
                "{what}: {error}"
            );
        }
        if done(server) {
            return;
        }
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A Shared root outside its generation's scope (a Web root next to its
/// browser scope) that ignores its stop is killed by its own pidfd at the
/// stop deadline; the browser scope is then put down and removed, and the
/// group gives both outputs back (decision `manager/root-stop-bound-outside-scope`).
#[cfg(target_os = "linux")]
#[test]
fn group_root_outside_its_scope_is_killed_at_its_stop_deadline() {
    use super::super::tests::{expire_kill_deadline, kill_deadline};
    use std::os::unix::process::ExitStatusExt;

    let mut fixture = RuntimeFixture::with_root(true);
    let mut group = fixture.group.take().unwrap();
    let ticket = group.worker.ticket;
    let request = ticket.request;
    let parent = fixture.base.root.clone();
    let scope = parent.join(format!("web-{request}"));
    let server = &mut fixture.base.server;
    server
        .recovery
        .test_hold_browser_generation(&group.owner.output, ticket, &parent);
    assert!(!server.recovery.fenced(ticket));
    // A browser process is still alive in the scope.
    fs::write(scope.join("cgroup.events"), b"populated 1\n").unwrap();

    let before = Instant::now();
    group.stop().unwrap();
    let kill_at = kill_deadline(&group.worker);
    assert!(kill_at >= before + WORKER_STOP_GRACE);
    assert!(kill_at <= Instant::now() + WORKER_STOP_GRACE);
    server.groups.insert("desk".into(), group);
    let _ = server.poll();
    let root = &mut server.groups.get_mut("desk").unwrap().worker;
    assert!(
        root.owned.try_wait().unwrap().is_none(),
        "killed before its deadline"
    );
    expire_kill_deadline(root);

    poll_stopped_root(server, "the root was killed at its deadline", |server| {
        server.groups["desk"].worker.exit.is_some()
    });
    let root = &server.groups["desk"].worker;
    assert_eq!(
        root.exit.unwrap().signal(),
        Some(rustix::process::Signal::KILL.as_raw())
    );
    assert_eq!(root.stop, WorkerStop::Escalated);

    // After the root's reap the browser scope is killed at the generation's
    // own deadline, then removed once empty.
    server
        .poll_owned_recovery_at(Instant::now() + Duration::from_secs(60))
        .unwrap();
    assert_eq!(fs::read_to_string(scope.join("cgroup.kill")).unwrap(), "1");
    fs::write(scope.join("cgroup.events"), b"populated 0\n").unwrap();
    poll_stopped_root(server, "the stopped group retired", |server| {
        !server.recovery.has_generation(request) && !server.groups.contains_key("desk")
    });
    assert!(!scope.exists());
    for name in ["A", "B"] {
        assert!(!server.output_held_by_group(name), "{name}");
    }
}

/// The kill of an overdue group root reads nothing from its stream: a
/// member receipt the root sent before its deadline is the group's to
/// record, also when the kill comes in the same poll.
#[cfg(target_os = "linux")]
#[test]
fn overdue_group_root_kill_leaves_member_receipts_to_the_group() {
    use super::super::tests::expire_kill_deadline;
    use std::io::Write as _;

    let mut fixture = RuntimeFixture::with_root(true);
    fixture.bind_and_prepare(0);
    let parent = fixture.base.root.clone();
    let mut group = fixture.group.take().unwrap();
    let ticket = group.worker.ticket;
    let nonce = 9;
    group.stop_member(0, nonce).unwrap();
    assert_eq!(group.members[0].stage, MemberStage::Detaching);
    let bound = &group.members[0].expected;
    let withdrawal = wlr_platform::VisualWithdrawalRequest {
        sequence: nonce,
        expected: bound.current.unwrap().binding,
    };
    let receipt = wlr_platform::VisualWithdrawalReceipt {
        request: withdrawal,
        binding: withdrawal.expected,
    };
    let detached = Message::Member {
        address: bound.address.clone(),
        event: MemberEvent::Detached(receipt),
    };
    let message: Value = serde_json::from_slice(&detached.encode().unwrap()).unwrap();
    let detached = json!({"event":"shared-member","request":ticket.request,"message":message});
    let stop_target = json!({"event":"shared-member-stop-target","request":ticket.request,
        "output":bound.address.output,"member_request":bound.address.ticket.request,
        "member_connection":bound.address.ticket.connection,
        "withdrawal":crate::manager_visual::request_value(withdrawal)});
    let server = &mut fixture.base.server;
    server
        .recovery
        .test_hold_browser_generation(&group.owner.output, ticket, &parent);
    group.stop().unwrap();
    fixture
        .peer
        .write_all(format!("{stop_target}\n{detached}\n").as_bytes())
        .unwrap();
    expire_kill_deadline(&mut group.worker);
    server.groups.insert("desk".into(), group);

    server.poll().unwrap();
    let group = &server.groups["desk"];
    assert_eq!(group.worker.stop, WorkerStop::Escalated);
    assert_eq!(group.members[0].stage, MemberStage::Detached);
    assert_eq!(group.members[0].visual_receipt, Some(receipt));
}

/// A root inside its generation's scope is stopped only through that
/// scope: its own pidfd is never signalled, and at the generation's
/// deadline the scope's `cgroup.kill` takes it.
#[cfg(target_os = "linux")]
#[test]
fn group_root_in_its_scope_stops_only_through_its_scope() {
    use super::super::tests::expire_kill_deadline;

    let mut fixture = RuntimeFixture::with_root(true);
    let mut group = fixture.group.take().unwrap();
    let ticket = group.worker.ticket;
    let parent = fixture.base.root.clone();
    let scope = parent.join(format!("worker-{}", ticket.request));
    let server = &mut fixture.base.server;
    server
        .recovery
        .test_hold_removable_generation(&group.owner.output, ticket, &parent);
    assert!(server.recovery.fenced(ticket));
    fs::write(scope.join("cgroup.events"), b"populated 1\n").unwrap();
    group.stop().unwrap();
    expire_kill_deadline(&mut group.worker);
    server.groups.insert("desk".into(), group);

    for _ in 0..3 {
        let _ = server.poll();
    }
    let root = &mut server.groups.get_mut("desk").unwrap().worker;
    assert!(matches!(root.stop, WorkerStop::Requested { .. }));
    assert!(root.owned.try_wait().unwrap().is_none());
    assert_eq!(fs::read_to_string(scope.join("cgroup.kill")).unwrap(), "");
    server
        .poll_owned_recovery_at(Instant::now() + Duration::from_secs(60))
        .unwrap();
    assert_eq!(fs::read_to_string(scope.join("cgroup.kill")).unwrap(), "1");
    let group = server.groups.get_mut("desk").unwrap();
    assert!(matches!(group.worker.stop, WorkerStop::Requested { .. }));
    // The stand-in scope kills nothing: the kernel's `cgroup.kill` would.
    kill_root(group);
}

#[path = "topology_refusals.rs"]
mod topology_refusals;

/// The running Web group `desk` (A and B) under the saved intent, its
/// generation registered with the delegated capability: its browser scope
/// `scopes/web-<request>` holds the browser, its root lies outside.
#[cfg(target_os = "linux")]
fn running_web_desk() -> (RuntimeFixture, std::path::PathBuf) {
    use crate::manager_runtime::group_edit::GroupEntry;
    let mut fixture = RuntimeFixture::web();
    let scopes = fixture.base.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let (server, group) = fixture.parts();
    let mut desired = server.desired_edit();
    desired.groups.push(GroupEntry {
        id: "desk".into(),
        members: vec!["A".into(), "B".into()],
    });
    server.set_desired(&desired).unwrap();
    server.enabled = ["A", "B"].map(String::from).into();
    server.recovery.change_intent(RESTART_KEY).unwrap();
    server.persist(None, true).unwrap();
    server.recovery.test_capability(&scopes);
    server
        .recovery
        .test_launch_generation(&group.owner, group.worker.ticket, &scopes)
        .unwrap();
    let ticket = group.worker.ticket;
    assert!(!server.recovery.fenced(ticket));
    assert!(server.recovery.proves_extinction(ticket));
    let browser = scopes.join(format!("web-{}", ticket.request));
    assert!(browser.is_dir());
    (fixture, browser)
}

/// Decision `shared/web-groups`: the root of a Web group lies outside its
/// generation's browser scope, yet that scope proves the generation's end,
/// so a settled Web group is ready for the Shared ExecStop quiesce.
#[cfg(target_os = "linux")]
#[test]
fn web_group_root_is_quiesce_ready_without_a_root_scope() {
    let (mut fixture, _browser) = running_web_desk();
    fixture.activate_member(0);
    fixture.activate_member(1);
    let server = &mut fixture.base.server;
    server
        .groups
        .insert("desk".into(), fixture.group.take().unwrap());
    assert!(server.shared_groups_quiesce_ready());
}

/// Decision `shared/web-groups`: a showing Web group whose root crashes after
/// its browser is gone proves its end by the empty browser scope, retires
/// and waits for its restart after the normal backoff, like an independent
/// Web worker.
#[cfg(target_os = "linux")]
#[test]
fn web_group_crash_with_empty_browser_scope_enters_restart_backoff() {
    use wlr_control::protocol::RestartState;
    let (mut fixture, browser) = running_web_desk();
    let mut group = fixture.group.take().unwrap();
    group.worker.stage = Stage::Active;
    group.audio_permitted = true;
    run_members(&mut group);
    kill_root(&mut group);
    let server = &mut fixture.base.server;
    server.groups.insert("desk".into(), group);
    server
        .poll_groups()
        .expect("a group crash is not a manager-wide error");
    assert!(server.groups["desk"].crashed);
    assert!(server.recovery.auto_restarting(RESTART_KEY));
    server.poll_owned_recovery().unwrap();
    assert!(!browser.exists(), "the empty browser scope is removed");
    server.poll_groups().unwrap();
    assert!(
        server.groups.is_empty(),
        "an extinct crashed group is retired"
    );
    let status = server.wire_status(&mut super::super::control::WireCache::default());
    let restart = process_restart(&status, "A").unwrap();
    assert_eq!(
        (restart.state, restart.failures),
        (RestartState::Waiting, 1)
    );
}
