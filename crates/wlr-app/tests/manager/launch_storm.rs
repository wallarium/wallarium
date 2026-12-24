//! The manager never starts processes without end: a simulated desktop whose
//! processes answer like real ones (they show, refuse their content, leave,
//! crash or lose their monitor) while the user changes wallpapers. Whatever
//! the order, the launches stop and the state settles.
//!
//! The manager, its poll, its plans and the restart rules are the real ones;
//! the processes are idle CPU children whose wire the test speaks.
use super::*;
use crate::manager_runtime::group_runtime::transitions::seam;
use crate::manager_runtime::tests::{Fixture, child_worker, children::Children};
use crate::manager_runtime::{Stage, WorkerStop};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    process::Stdio,
    rc::Rc,
};
use wlr_control::protocol::{
    Event, OutputAssignments, OutputSet, ProblemCode, Reply, ServerFrame, TransactionPhase,
};

const OUTPUTS: [&str; 3] = ["A", "B", "C"];

/// What the test already said for one process.
struct Process {
    peer: UnixStream,
    /// Lets the child end after SIGTERM: a real process first says how it ends.
    exit_gate: UnixStream,
    launched: bool,
    receipt: bool,
    /// Passes until it speaks: a process takes longer to start than the
    /// manager takes to look at it.
    silent: usize,
    /// Last frame sequence of an independent process.
    sequence: u64,
    submitted: Option<u64>,
    /// Member tickets of a group root it already released.
    released: std::collections::BTreeSet<u64>,
    /// The launch it was started for, as its scope is named.
    request: u64,
    /// How many processes started before it.
    order: usize,
    /// Passes until it exits after its goodbye.
    exits_in: Option<usize>,
    ended: bool,
}

struct World {
    /// Starts a child for each process the manager starts, and holds them:
    /// they end when it is dropped.
    _launching: seam::Launching,
    /// Children started since the last [`World::note_launches`].
    started: Rc<RefCell<Vec<(u32, Process)>>>,
    processes: std::collections::BTreeMap<u32, Process>,
    fixture: Fixture,
    scopes: std::path::PathBuf,
    good: [Assignment; 2],
    broken: Assignment,
    /// [`Process::silent`] of a new process.
    start_up: Rc<Cell<usize>>,
    /// Outputs whose monitor is unplugged.
    unplugged: std::collections::BTreeSet<String>,
    /// The surfaces on each monitor, the topmost last: the process that
    /// presented there and its project.
    pictures: std::collections::BTreeMap<String, Vec<(u32, PathBuf)>>,
    /// Processes that do not answer a request to leave.
    deaf: std::collections::BTreeSet<u32>,
    /// Passes between the goodbye of a process and its exit.
    lingers: usize,
    /// Revision of the last command the manager accepted.
    accepted: Option<u64>,
    /// The time [`Self::minutes`] let pass.
    passed: Duration,
    launches: usize,
    /// Processes ever started; [`Process::order`] counts them.
    births: usize,
    /// Every Shared process fails to prepare, whatever its wallpaper.
    sick_groups: bool,
    /// Every Shared process never gets ready, whatever its wallpaper.
    late_groups: bool,
    /// No process ever gets this one ready.
    late: Assignment,
    /// Scopes of dead processes that still hold one of their own.
    leftovers: Vec<PathBuf>,
    /// A Shared process that refuses its wallpaper ends before its members
    /// exist: only its receipt says why.
    early_refusals: bool,
}

fn on(assignment: &Assignment, output: &str) -> Assignment {
    Assignment {
        output: output.into(),
        ..assignment.clone()
    }
}

/// Every process the manager starts is a child that waits for its gate.
fn launch_children(
    scopes: std::path::PathBuf,
    started: Rc<RefCell<Vec<(u32, Process)>>>,
    start_up: Rc<Cell<usize>>,
) -> seam::Launching {
    let mut children = Children::new();
    seam::launch_with(scopes, move |key| {
        let (stream, peer) = UnixStream::pair().unwrap();
        let (exit_gate, gate) = UnixStream::pair().unwrap();
        let gate = Stdio::from(std::os::fd::OwnedFd::from(gate));
        let worker = child_worker(&mut children, key, "gated-exit", gate, stream);
        peer.set_nonblocking(true).unwrap();
        let process = Process {
            peer,
            exit_gate,
            launched: false,
            receipt: false,
            silent: start_up.get(),
            sequence: 0,
            submitted: None,
            released: Default::default(),
            request: 0,
            order: 0,
            exits_in: None,
            ended: false,
        };
        started.borrow_mut().push((worker.owned.id(), process));
        worker
    })
}

impl World {
    /// Nothing is assigned yet.
    fn new() -> Self {
        let mut fixture = Fixture::new();
        let good = ["first", "second"].map(|name| fixture.scene_assignment(name));
        let broken = fixture.scene_assignment("broken");
        let late = fixture.scene_assignment("late");
        fixture.install(Vec::new());
        let scopes = fixture.root.join("scopes");
        std::fs::create_dir(&scopes).unwrap();
        fixture.server.recovery.test_capability(&scopes);
        let started = Rc::default();
        let start_up = Rc::new(Cell::new(3));
        Self {
            _launching: launch_children(scopes.clone(), Rc::clone(&started), Rc::clone(&start_up)),
            started,
            fixture,
            scopes,
            good,
            broken,
            start_up,
            processes: Default::default(),
            unplugged: Default::default(),
            pictures: Default::default(),
            deaf: Default::default(),
            lingers: 0,
            accepted: None,
            passed: Duration::ZERO,
            launches: 0,
            births: 0,
            sick_groups: false,
            late_groups: false,
            late,
            leftovers: Vec::new(),
            early_refusals: false,
        }
    }

    fn server(&mut self) -> &mut Server {
        &mut self.fixture.server
    }

    /// What another process did never takes the monitor away from an output
    /// that shows its wallpaper, nor makes it wait for `recover`.
    fn shown_outputs_are_present(&self) {
        let server = &self.fixture.server;
        for (name, worker) in &server.active {
            if worker.stage != Stage::Active || self.unplugged.contains(name) {
                continue;
            }
            assert_ne!(
                server.state.outputs[name].connection,
                crate::manager::Connection::Absent,
                "{name} shows its wallpaper without a monitor"
            );
            assert!(server.group_member_fault(name).is_none(), "{name}");
        }
    }

    /// Counts the processes the manager started.
    fn note_launches(&mut self) {
        for (pid, mut process) in self.started.borrow_mut().drain(..) {
            process.order = self.births;
            self.births += 1;
            self.processes.insert(pid, process);
        }
        let server = &self.fixture.server;
        let workers = server
            .candidates
            .values()
            .chain(server.active.values())
            .chain(&server.quarantine)
            .chain(server.groups.values().map(|group| &group.worker))
            .chain(server.group_candidates.values().map(|group| &group.worker));
        let mut taken = Vec::new();
        for worker in workers {
            let pid = worker.owned.id();
            let process = self.processes.get_mut(&pid).unwrap_or_else(|| {
                panic!(
                    "no child of the test: {pid} on {} {:?} {:?}",
                    worker.output, worker.ticket, worker.stage
                )
            });
            if !process.launched {
                process.launched = true;
                process.request = worker.ticket.request;
                taken.push((worker.output.clone(), worker.ticket));
            }
        }
        for (output, ticket) in taken {
            self.launches += 1;
            if OUTPUTS.contains(&output.as_str()) {
                self.fixture.server.recovery.test_hold_removable_generation(
                    &output,
                    ticket,
                    &self.scopes,
                );
            }
        }
    }

    /// One pass of the manager loop, then every process answers it.
    fn step(&mut self) {
        self.end_killed_leftovers();
        self.end_lingering();
        // A failed process is an error of the pass, as in the manager loop:
        // logged, and the loop goes on.
        if let Err(error) = self.server().poll() {
            eprintln!("storm poll: {error:#}");
        }
        self.note_launches();
        self.server().run_accepted_work();
        self.note_launches();
        self.server().output_owners_invariant().unwrap();
        self.shown_outputs_are_present();
        for process in self
            .processes
            .values_mut()
            .filter(|process| process.launched)
        {
            process.silent = process.silent.saturating_sub(1);
        }
        self.answer_independent();
        self.answer_groups();
        std::thread::sleep(Duration::from_micros(300));
    }

    fn say(&mut self, pid: u32, event: &Value) {
        // A process that already left cannot be spoken for.
        let _ = send(&mut self.processes.get_mut(&pid).unwrap().peer, event);
    }

    /// The terminal receipt of `pid` and its exit. A group root whose outputs
    /// failed cannot call its end clean.
    fn leave(&mut self, pid: u32, request: u64, group: bool, error: Option<&str>) {
        if self.deaf.contains(&pid) {
            return;
        }
        let process = self.processes.get_mut(&pid).unwrap();
        if std::mem::replace(&mut process.receipt, true) {
            return;
        }
        if group {
            self.say(
                pid,
                &json!({"event":"shared-source-retired","request":request,"clean":true}),
            );
        }
        self.say(
            pid,
            &json!({"event":"retired","request":request,"clean":!(group && error.is_some()),
                "ok":error.is_none(),"error":error}),
        );
        if self.lingers == 0 {
            self.end(pid, rustix::process::Signal::TERM);
        } else {
            self.close_surfaces(pid);
            self.processes.get_mut(&pid).unwrap().exits_in = Some(self.lingers);
        }
    }

    /// Ends the processes that said goodbye [`Self::lingers`] passes ago.
    fn end_lingering(&mut self) {
        let mut over = Vec::new();
        for (pid, process) in &mut self.processes {
            if let Some(passes) = process.exits_in.take() {
                if passes > 1 {
                    process.exits_in = Some(passes - 1);
                } else {
                    over.push(*pid);
                }
            }
        }
        for pid in over {
            self.end(pid, rustix::process::Signal::TERM);
        }
    }

    /// `pid` put `project` on the monitor of `output`.
    fn present(&mut self, output: &str, pid: u32, project: &std::path::Path) {
        let surfaces = self.pictures.entry(output.into()).or_default();
        surfaces.retain(|(shown_by, _)| *shown_by != pid);
        surfaces.push((pid, project.to_owned()));
    }

    /// The picture on the monitor of `output`, and the process it is from.
    fn picture(&self, output: &str) -> Option<&(u32, PathBuf)> {
        self.pictures.get(output)?.last()
    }

    /// The surfaces of a process that ended or said goodbye are gone.
    fn close_surfaces(&mut self, pid: u32) {
        for surfaces in self.pictures.values_mut() {
            surfaces.retain(|(shown_by, _)| *shown_by != pid);
        }
    }

    /// Opens the gate of `pid` and ends it.
    fn end(&mut self, pid: u32, by: rustix::process::Signal) {
        let process = self.processes.get_mut(&pid).unwrap();
        process.ended = true;
        // A process that already left has closed its end.
        let _ = std::io::Write::write_all(&mut process.exit_gate, &[1]);
        self.close_surfaces(pid);
        signal(pid, by);
    }

    fn answer_independent(&mut self) {
        let server = &self.fixture.server;
        let workers: Vec<_> = server
            .candidates
            .iter()
            .chain(&server.active)
            .map(|(name, worker)| (name.clone(), worker))
            .chain(
                server
                    .quarantine
                    .iter()
                    .map(|worker| (worker.output.clone(), worker)),
            )
            .map(|(name, worker)| {
                let assignment = server
                    .candidate_assignment(&name, worker.ticket)
                    .or_else(|| server.state.outputs.get(&name)?.confirmed.as_ref())
                    .map(|assignment| assignment.project.clone());
                (
                    name,
                    worker.owned.id(),
                    worker.ticket.request,
                    worker.stage,
                    worker.stop != WorkerStop::NotRequested || worker.stage == Stage::Retiring,
                    worker.exit.is_some(),
                    assignment,
                )
            })
            .collect();
        for (name, pid, request, stage, leaving, gone, project) in workers {
            if gone {
                continue;
            }
            if leaving {
                self.leave(pid, request, false, None);
                continue;
            }
            if self.processes[&pid].silent > 0 {
                continue;
            }
            let late = project.as_ref() == Some(&self.late.project);
            if project.as_ref() == Some(&self.broken.project)
                && matches!(
                    stage,
                    Stage::Launched | Stage::Waiting | Stage::Content | Stage::Preparing
                )
            {
                self.leave(pid, request, false, Some("the wallpaper cannot be read"));
                continue;
            }
            let plugged = !self.unplugged.contains(&name);
            let process = self.processes.get_mut(&pid).unwrap();
            match stage {
                Stage::Launched | Stage::Waiting if plugged => {
                    process.sequence += 1;
                    process.submitted = None;
                    let sequence = process.sequence;
                    self.say(
                        pid,
                        &json!({"event":"configuring","request":request,"sequence":sequence}),
                    );
                    if late {
                        continue;
                    }
                    self.say(
                        pid,
                        &json!({"event":"prepared","request":request,"sequence":sequence,"width":8,"height":4,"rgba_bytes":128}),
                    );
                }
                Stage::Launched => self.say(
                    pid,
                    &json!({"event":"waiting-for-output","request":request,"preflight":"no output"}),
                ),
                Stage::Prepared | Stage::Submitted if process.submitted.is_none() && plugged => {
                    process.submitted = Some(0);
                    let sequence = process.sequence;
                    self.say(
                        pid,
                        &json!({"event":"first-present-submitted","request":request,"sequence":sequence,"confirmation":0}),
                    );
                    if let Some(project) = &project {
                        self.present(&name, pid, project);
                    }
                }
                Stage::Confirming if process.submitted != Some(1) => {
                    process.submitted = Some(1);
                    let sequence = process.sequence;
                    self.say(
                        pid,
                        &json!({"event":"first-present-submitted","request":request,"sequence":sequence,"confirmation":1}),
                    );
                }
                _ => {}
            }
        }
    }

    fn answer_groups(&mut self) {
        for candidate in [true, false] {
            let ids: Vec<_> = {
                let server = &self.fixture.server;
                let map = if candidate {
                    &server.group_candidates
                } else {
                    &server.groups
                };
                map.keys().cloned().collect()
            };
            for id in ids {
                self.answer_group(&id, candidate);
            }
        }
    }

    fn answer_group(&mut self, id: &str, candidate: bool) {
        let server = &mut self.fixture.server;
        let take = |server: &mut Server| {
            if candidate {
                server.group_candidates.remove(id)
            } else {
                server.groups.remove(id)
            }
        };
        let Some(mut group) = take(server) else {
            return;
        };
        let pid = group.worker.owned.id();
        let root = group.worker.ticket.request;
        let mut presents = Vec::new();
        let gone =
            group.worker.exit.is_some() || (self.processes[&pid].silent > 0 && !group.stopping);
        let late = self.late_groups || group.specification.members[0].project == self.late.project;
        let refuses =
            self.sick_groups || group.specification.members[0].project == self.broken.project;
        if !gone && !group.stopping && !refuses {
            group.profile = true;
            for index in 0..group.members.len() {
                let member = &group.members[index];
                let plugged = !self.unplugged.contains(&member.expected.address.output);
                if member.stop_requested || !plugged {
                    continue;
                }
                let address = member.expected.address.clone();
                let event = match (member.stage, member.expected.current) {
                    (MemberStage::Waiting, current) => {
                        let binding = binding(u64::from(pid) * 8 + index as u64);
                        let sequence = member
                            .contexts
                            .back()
                            .copied()
                            .or(current)
                            .map_or(1, |context| context.sequence + 1);
                        let physical = binding.size.physical;
                        let shown = server.group_member_event(
                            &mut group,
                            Message::Member {
                                address: address.clone(),
                                event: MemberEvent::VisualState { binding, sequence },
                            },
                        );
                        if late
                            || shown.is_err()
                            || group.members[index].stage != MemberStage::Preparing
                        {
                            continue;
                        }
                        MemberEvent::Prepared {
                            binding,
                            sequence,
                            receipt: RenderReceipt {
                                ticket: address.ticket,
                                width: physical.width,
                                height: physical.height,
                                rgba_bytes: physical.width as usize * physical.height as usize * 4,
                            },
                        }
                    }
                    (MemberStage::Submitted | MemberStage::Confirming, Some(context))
                        if !member.actual_confirmed =>
                    {
                        let project = group.specification.members[index].project.clone();
                        presents.push((address.output.clone(), project));
                        MemberEvent::FirstPresent(SentFrame {
                            context,
                            lane: LaneSample {
                                lifetime: index as u64 + 11,
                                generation: 1,
                                demand: 0,
                                publication: [1, context.confirmation + 1],
                            },
                        })
                    }
                    _ => continue,
                };
                // A member that lost its role answers for itself on the wire.
                let _ = server.group_member_event(&mut group, Message::Member { address, event });
            }
        }
        for (output, project) in presents {
            self.present(&output, pid, &project);
        }
        let server = &mut self.fixture.server;
        let leaving: Vec<_> = group
            .members
            .iter()
            .filter(|member| member.stage == MemberStage::Detaching)
            .map(|member| {
                (
                    member.expected.address.clone(),
                    member.expected.current,
                    member.stop_nonce,
                    member.expected.withdrawal.is_some(),
                )
            })
            .collect();
        let stopping = group.stopping;
        let first = group.members[0].expected.address.clone();
        if candidate {
            server.group_candidates.insert(id.to_owned(), group);
        } else {
            server.groups.insert(id.to_owned(), group);
        }
        if gone {
            return;
        }
        if refuses && !stopping {
            let failed = Message::Member {
                address: first,
                event: MemberEvent::MemberFailed("the wallpaper cannot be read".into()),
            };
            let message: Value = serde_json::from_slice(&failed.encode().unwrap()).unwrap();
            if !self.processes[&pid].receipt {
                if !self.early_refusals {
                    self.say(
                        pid,
                        &json!({"event":"shared-member","request":root,"message":message}),
                    );
                }
                self.leave(pid, root, true, Some("the wallpaper cannot be read"));
            }
            return;
        }
        if stopping {
            self.leave(pid, root, true, None);
            return;
        }
        if self.deaf.contains(&pid) {
            return;
        }
        for (address, current, nonce, targeted) in leaving {
            let process = self.processes.get_mut(&pid).unwrap();
            if !process.released.insert(address.ticket.request) {
                continue;
            }
            if let Some(surfaces) = self.pictures.get_mut(&address.output) {
                surfaces.retain(|(shown_by, _)| *shown_by != pid);
            }
            let ids = json!({"output":address.output,"member_request":address.ticket.request,
                "member_connection":address.ticket.connection,"request":root});
            let with = |mut value: Value, event: &str| {
                value["event"] = json!(event);
                value
            };
            let (Some(current), Some(nonce)) = (current, nonce) else {
                self.say(pid, &with(ids, "shared-member-unbound-cancelled"));
                continue;
            };
            let request = wlr_platform::VisualWithdrawalRequest {
                sequence: nonce,
                expected: current.binding,
            };
            if !targeted {
                let mut target = with(ids, "shared-member-stop-target");
                target["withdrawal"] = crate::manager_visual::request_value(request);
                self.say(pid, &target);
            }
            let detached = Message::Member {
                address,
                event: MemberEvent::Detached(wlr_platform::VisualWithdrawalReceipt {
                    request,
                    binding: current.binding,
                }),
            };
            let message: Value = serde_json::from_slice(&detached.encode().unwrap()).unwrap();
            self.say(
                pid,
                &json!({"event":"shared-member","request":root,"message":message}),
            );
        }
    }

    /// The user's command; a refusal is an answer too.
    fn command(&mut self, request: Request) -> Result<()> {
        let what = format!("{request:?}");
        let result = run_accepted(self.server(), request).map(|reply| {
            if let ServerFrame::Result {
                reply: Reply::Accepted { revision, .. },
                ..
            } = reply
            {
                self.accepted = Some(revision);
            }
        });
        if let Err(error) = &result {
            eprintln!("storm command refused: {error:#}: {what}");
        }
        self.note_launches();
        // A stopped process says goodbye before the next pass sees it gone.
        self.answer_independent();
        self.answer_groups();
        result
    }

    fn assign(&mut self, assignment: &Assignment, outputs: &[&str]) -> Result<()> {
        let assignments: Vec<_> = outputs.iter().map(|name| on(assignment, name)).collect();
        self.command(Request::SetAssignment {
            assignments: OutputAssignments::new(
                assignments.iter().map(Assignment::to_wire).collect(),
            )
            .unwrap(),
            expected_assignment: None,
            wallpapers: Default::default(),
        })
    }

    fn stop(&mut self, outputs: &[&str]) -> Result<()> {
        let outputs =
            OutputSet::new(outputs.iter().map(|name| (*name).to_owned()).collect()).unwrap();
        self.command(Request::Stop {
            outputs: Some(outputs),
        })
    }

    /// The plan puts A and B into one process of `assignment`, and no change
    /// of the user can be rolled back any more.
    fn owe_merge(&mut self, assignment: &Assignment) {
        let server = self.server();
        let mut desired = server.desired_edit();
        for name in ["A", "B"] {
            desired
                .assignments
                .insert(name.into(), on(assignment, name));
        }
        desired.groups = vec![crate::manager_runtime::group_edit::GroupEntry {
            id: "auto-1".into(),
            members: vec!["A".into(), "B".into()],
        }];
        server.set_desired(&desired).unwrap();
        server.launches.insert(Launch::Group("auto-1".into()));
    }

    fn remove(&mut self, outputs: &[&str]) -> Result<()> {
        let outputs = OutputSet::new(outputs.iter().map(|name| (*name).to_owned()).collect());
        self.command(Request::RemoveAssignment {
            outputs: outputs.unwrap(),
        })
    }

    fn start(&mut self) -> Result<()> {
        self.command(Request::Start { outputs: None })
    }

    /// A change of the sound of what `output` shows: no new process.
    fn volume(&mut self, output: &str, volume: u8) -> Result<()> {
        let wallpaper = self.server().desired[output].project.clone();
        self.command(Request::SetWallpaperAudio {
            wallpaper,
            audio: crate::config::WallpaperAudio {
                volume,
                ..Default::default()
            }
            .wire(),
            expected_audio: None,
        })
    }

    /// The monitor of `output` goes away; every process on it says so.
    fn unplug(&mut self, output: &str) {
        if !self.unplugged.insert(output.to_owned()) {
            return;
        }
        self.pictures.remove(output);
        let server = &self.fixture.server;
        let mut lost = Vec::new();
        for worker in server
            .candidates
            .get(output)
            .into_iter()
            .chain(server.active.get(output))
            .filter(|worker| worker.exit.is_none() && worker.stop == WorkerStop::NotRequested)
        {
            lost.push((
                worker.owned.id(),
                json!({"event":"waiting-for-output","request":worker.ticket.request,"preflight":"output disappeared"}),
            ));
        }
        for group in server
            .groups
            .values()
            .chain(server.group_candidates.values())
        {
            for member in group.members.iter().filter(|member| {
                member.expected.address.output == output
                    && member.expected.current.is_some()
                    && !member.stop_requested
            }) {
                let address = &member.expected.address;
                lost.push((
                    group.worker.owned.id(),
                    json!({"event":"shared-member-unbound","request":group.worker.ticket.request,
                        "output":output,"member_request":address.ticket.request,
                        "member_connection":address.ticket.connection}),
                ));
            }
        }
        for (pid, event) in lost {
            self.say(pid, &event);
        }
    }

    /// The display is gone and every process ends, `silent` or saying why. A
    /// separate process that shows always says it: what its silent death does
    /// to the change that replaces it has nothing to do with the display.
    fn lose_display(&mut self, silent: bool) {
        let server = &self.fixture.server;
        let active = server.active.values();
        let showing: Vec<u64> = active.map(|worker| worker.ticket.request).collect();
        let groups = server
            .groups
            .values()
            .chain(server.group_candidates.values());
        let live: Vec<_> = server
            .candidates
            .values()
            .chain(server.active.values())
            .chain(&server.quarantine)
            .chain(groups.map(|group| &group.worker))
            .filter(|worker| worker.exit.is_none())
            .map(|worker| (worker.owned.id(), worker.ticket.request))
            .collect();
        for (pid, request) in live {
            if std::mem::replace(&mut self.processes.get_mut(&pid).unwrap().receipt, true) {
                continue;
            }
            if !silent || showing.contains(&request) {
                self.say(
                    pid,
                    &json!({"event":"retired","request":request,"clean":true,"ok":false,
                        "cause":"compositor-lost","error":"Wayland connection lost"}),
                );
            }
            self.end(pid, rustix::process::Signal::TERM);
        }
    }

    /// `minutes` pass: every pause between restarts and every time to get
    /// ready runs out in each.
    fn minutes(&mut self, minutes: usize, what: &str) {
        for _ in 0..minutes {
            self.rest(what);
            self.waits_are_over();
            self.rest(what);
            // One wait can begin where another ended: the time adds up.
            self.passed += Duration::from_secs(60);
            let later = Instant::now() + self.passed;
            if let Err(error) = self.server().poll_owned_recovery_at(later) {
                eprintln!("storm restart: {error:#}");
            }
            self.note_launches();
            self.server().settle_transactions_at(later);
        }
        self.rest(what);
        self.server().settle_transactions();
    }

    /// [`Self::settle`] by what the status tells: over soon once it promises
    /// nothing more, and patient while it does.
    fn rest(&mut self, what: &str) {
        const QUIET: usize = 15;
        const PATIENT: usize = 60;
        const LIMIT: usize = 24;
        let before = self.launches;
        let (mut quiet, mut last) = (0, (self.launches, Vec::new()));
        loop {
            self.step();
            let outputs = self.server().wire_status(&mut Default::default()).outputs;
            let told: Vec<_> = outputs
                .into_iter()
                .map(|output| (output.stage, output.transition, output.recovery))
                .collect();
            let promises = told.iter().any(|(stage, transition, _)| {
                use wlr_control::protocol::Stage;
                transition.is_some()
                    || !matches!(
                        stage,
                        Stage::Active | Stage::Stopped | Stage::RecoveryRequired
                    )
            });
            let now = (self.launches, told);
            quiet = if now == last { quiet + 1 } else { 0 };
            last = now;
            if quiet >= if promises { PATIENT } else { QUIET } {
                break;
            }
            assert!(
                self.launches - before <= LIMIT,
                "{what}: {} launches and no end",
                self.launches - before
            );
        }
    }

    /// The time of every process that never gets ready is up, and the wait
    /// for every process that ended.
    fn waits_are_over(&mut self) {
        let now = Instant::now();
        let ended: Vec<u32> = self
            .processes
            .iter()
            .filter(|(_, process)| process.ended)
            .map(|(pid, _)| *pid)
            .collect();
        let (late, late_groups) = (self.late.project.clone(), self.late_groups);
        let server = self.server();
        let late_outputs: Vec<_> = server
            .candidates
            .iter()
            .filter(|(name, worker)| {
                let assignment = server.candidate_assignment(name, worker.ticket);
                assignment.is_some_and(|assignment| assignment.project == late)
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in late_outputs {
            server.candidates.get_mut(&name).unwrap().deadline = Some(now);
        }
        for worker in server
            .active
            .values_mut()
            .chain(server.candidates.values_mut())
            .chain(&mut server.quarantine)
            .chain(server.groups.values_mut().map(|group| &mut group.worker))
            .chain(
                server
                    .group_candidates
                    .values_mut()
                    .map(|group| &mut group.worker),
            )
            .filter(|worker| ended.contains(&worker.owned.id()) && worker.deadline.is_some())
        {
            worker.deadline = Some(now);
        }
        for group in server
            .groups
            .values_mut()
            .chain(server.group_candidates.values_mut())
            .filter(|group| late_groups || group.specification.members[0].project == late)
        {
            for member in &mut group.members {
                if member.stage == MemberStage::Preparing && member.deadline.is_some() {
                    member.deadline = Some(now);
                }
            }
            if group.worker.deadline.is_some() {
                group.worker.deadline = Some(now);
            }
            if let Some(CandidatePhase::Preparing { deadline }) = &mut group.candidate_phase {
                *deadline = now;
            }
        }
    }

    /// A process that `pid` started will outlive it.
    fn leave_one_behind(&mut self, pid: u32) {
        let request = self.processes[&pid].request;
        let scope = self.scopes.join(format!("worker-{request}"));
        if scope.is_dir() {
            std::fs::write(scope.join("cgroup.events"), "populated 1\n").unwrap();
            self.leftovers.push(scope);
        }
    }

    fn leftovers_end(&mut self) {
        for scope in self.leftovers.drain(..) {
            leave_scope(&scope);
        }
    }

    /// The manager kills the whole scope of a process that is gone, and with
    /// it what the process left behind.
    fn end_killed_leftovers(&mut self) {
        self.leftovers.retain(|scope| {
            let killed = std::fs::read(scope.join("cgroup.kill"));
            let lives = killed.is_ok_and(|asked| asked.is_empty());
            if !lives {
                leave_scope(scope);
            }
            lives
        });
    }

    /// Settles again and again with every pause between restarts run out.
    fn settle_past_backoff(&mut self, what: &str) {
        for _ in 0..4 {
            self.settle(what);
            let later = Instant::now() + Duration::from_secs(9);
            if let Err(error) = self.server().poll_owned_recovery_at(later) {
                eprintln!("storm restart: {error:#}");
            }
            self.note_launches();
        }
        self.settle(what);
        self.server().settle_transactions();
    }

    /// How the changes of `output` ended so far.
    fn ends(&self, output: &str) -> Vec<TransactionPhase> {
        let events = self.fixture.server.events.iter();
        let ends = events.filter_map(|event| match event {
            Event::Transaction {
                output: name,
                phase,
                ..
            } if name == output => Some(*phase),
            _ => None,
        });
        ends.collect()
    }

    fn plug(&mut self, output: &str) {
        self.unplugged.remove(output);
    }

    /// Lets the desktop run until nothing starts any more.
    /// Returns the launches it took.
    fn settle(&mut self, what: &str) -> usize {
        const QUIET: usize = 60;
        const LIMIT: usize = 24;
        let before = self.launches;
        let mut quiet = 0;
        let mut last = self.launches;
        while quiet < QUIET {
            self.step();
            if self.launches == last {
                quiet += 1;
            } else {
                quiet = 0;
                last = self.launches;
            }
            assert!(
                self.launches - before <= LIMIT,
                "{what}: {} launches and no end; retired {:?}",
                self.launches - before,
                seam::retirements()
            );
        }
        self.launches - before
    }

    fn shows(&self, output: &str) -> Option<&std::path::Path> {
        let server = &self.fixture.server;
        server.owners(output).showing?;
        server.state.outputs[output]
            .confirmed
            .as_ref()
            .map(|assignment| assignment.project.as_path())
    }
}

/// The last process of `scope` ends. One the manager has given up is gone with
/// its directory.
fn leave_scope(scope: &std::path::Path) {
    if scope.is_dir() {
        std::fs::write(scope.join("cgroup.events"), "populated 0\n").unwrap();
    }
}

/// Ends a child and waits until it is gone, unreaped: what the manager sees
/// next does not depend on how fast the child dies. A child the manager
/// already reaped is left alone: its number may be another process's.
fn signal(pid: u32, signal: rustix::process::Signal) {
    use rustix::process::{WaitId, WaitIdOptions, waitid};
    let pid = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
    let ended = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    if waitid(WaitId::Pid(pid), ended | WaitIdOptions::NOHANG).is_err() {
        return;
    }
    rustix::process::kill_process(pid, signal).unwrap();
    waitid(WaitId::Pid(pid), ended).unwrap();
}

/// Release blocker 0.1.0: B is stopped, a broken wallpaper goes to A and B.
/// Its refusal gives A its own wallpaper back, which A never stopped
/// showing: nothing has to start.
#[test]
fn a_refused_merge_with_a_stopped_output_starts_nothing_more() {
    let mut world = World::new();
    let [first, second] = world.good.clone();
    world.assign(&first, &["A"]).unwrap();
    world.assign(&second, &["B"]).unwrap();
    world.settle("both show");
    world.stop(&["B"]).unwrap();
    world.settle("B stopped");
    assert_eq!(world.shows("A"), Some(first.project.as_path()));

    let broken = world.broken.clone();
    let before = world.launches;
    world.assign(&broken, &["A", "B"]).unwrap();
    world.settle("the refused merge");

    assert_eq!(world.launches - before, 1, "only the refused process");
    assert_eq!(world.shows("A"), Some(first.project.as_path()));
    let server = world.server();
    assert_eq!(server.desired["A"].project, first.project);
    assert!(!server.enabled.contains("B"));
    assert!(server.launches.is_empty());
    assert!(server.desired_group_of("A").is_none(), "A runs separately");
    let status = server.wire_status(&mut Default::default());
    let a = status
        .outputs
        .iter()
        .find(|output| output.name == "A")
        .unwrap();
    assert_eq!(a.stage, wlr_control::protocol::Stage::Active);
    assert!(a.recovery.is_none(), "{:?}", a.recovery);
    let rejected = a.last_rejected.as_ref().expect("the refusal is told");
    assert!(
        rejected.message.contains("the wallpaper cannot be read"),
        "{}",
        rejected.message
    );
    assert_ne!(
        a.last_failure.as_ref().map(|failure| failure.code.clone()),
        Some(ProblemCode::ProcessExited)
    );
}

/// The same after the service came back: `start` launched each output on its
/// own, the next change was refused as pending, then B stopped.
#[test]
fn a_refused_merge_after_an_unfinished_start_starts_nothing_more() {
    let mut world = World::new();
    let [first, second] = world.good.clone();
    world.assign(&first, &["A"]).unwrap();
    world.assign(&second, &["B"]).unwrap();
    world.settle("both show");
    world.stop(&["A", "B"]).unwrap();
    world.settle("both stopped");
    world.start().unwrap();
    world.step();
    assert!(world.server().owners("A").preparing.is_some());
    let again = world.assign(&first, &["A"]);
    assert!(again.is_err(), "the start is still pending");
    world.stop(&["B"]).unwrap();
    world.settle("A shows");
    assert_eq!(world.shows("A"), Some(first.project.as_path()));

    let broken = world.broken.clone();
    let before = world.launches;
    world.assign(&broken, &["A", "B"]).unwrap();
    world.settle("the refused merge");
    assert_eq!(world.launches - before, 1, "only the refused process");
    assert_eq!(world.shows("A"), Some(first.project.as_path()));
}

/// A merge of outputs whose monitors are gone waits for one of them: its
/// candidate would have nothing to prepare on.
#[test]
fn a_merge_without_a_monitor_waits_for_one() {
    let mut world = World::new();
    let [first, second] = world.good.clone();
    world.assign(&first, &["A"]).unwrap();
    world.assign(&second, &["B"]).unwrap();
    world.settle("both show");
    world.owe_merge(&first);
    let server = world.server();
    for name in ["A", "B"] {
        server.state.shown_connection(name, false);
    }
    let before = world.launches;
    for _ in 0..3 {
        world.server().launch_owed(false).unwrap();
        world.note_launches();
    }
    assert_eq!(world.launches, before, "no candidate without a monitor");
    assert_eq!(world.server().launches.len(), 1, "the launch stays owed");

    for name in ["A", "B"] {
        world.server().state.shown_connection(name, true);
    }
    world.settle("the monitors are back");
    assert_eq!(world.launches - before, 1);
    assert_eq!(world.shows("B"), Some(first.project.as_path()));
}

/// A merge that fails on its own, with nothing to roll back, ran its owed
/// launch: the same launch would fail again. What the outputs show stays,
/// and an output that shows its wallpaper does not wait for `recover`.
#[test]
fn a_merge_that_fails_on_its_own_is_not_launched_again() {
    let mut world = World::new();
    let [first, second] = world.good.clone();
    world.assign(&first, &["A"]).unwrap();
    world.assign(&second, &["B"]).unwrap();
    world.settle("both show");
    world.owe_merge(&first);
    world.sick_groups = true;
    let before = world.launches;
    world.settle("the failed merge");
    assert_eq!(world.launches - before, 1);
    assert!(world.server().launches.is_empty());
    assert_eq!(world.shows("A"), Some(first.project.as_path()));
    assert_eq!(world.shows("B"), Some(second.project.as_path()));
}

/// Leafing through wallpapers faster than they settle is no fault: each
/// change of the user starts the count of launches anew.
#[test]
fn leafing_through_wallpapers_never_meets_the_launch_limit() {
    leaf_through(&["A"]);
}

/// The same for two outputs that share a process.
#[test]
fn leafing_through_shared_wallpapers_never_meets_the_launch_limit() {
    leaf_through(&["A", "B"]);
}

fn leaf_through(outputs: &[&str]) {
    let changes = 2 * usize::from(crate::restart_policy::MAX_OWED_LAUNCHES) + 1;
    // Changed while the previous one prepares, and once it shows.
    for passes in [1, 2, 25] {
        let mut world = World::new();
        let [first, second] = world.good.clone();
        // Neither of the two is what shows at first: every change needs a
        // process of its own.
        let third = world.fixture.scene_assignment("third");
        world.assign(&first, outputs).unwrap();
        world.settle("the first wallpaper");
        let mut last = &first;
        for change in 0..changes {
            last = if change % 2 == 0 { &second } else { &third };
            world.assign(last, outputs).unwrap();
            for _ in 0..passes {
                world.step();
            }
            // Seen at once: the next change would wipe it.
            for name in outputs {
                let failure = &world.server().state.outputs[*name].last_failure;
                assert!(
                    failure.is_none(),
                    "{name}, {passes} passes, change {change}: {failure:?}"
                );
            }
        }
        world.settle("the last wallpaper");
        for name in outputs {
            assert_eq!(
                world.shows(name),
                Some(last.project.as_path()),
                "{name}, {passes} passes"
            );
        }
    }
}

/// The last defence: a rule that keeps owing the same launch ends after a
/// fixed number of processes, with a reason, and what shows stays. The next
/// user command starts anew.
#[test]
fn a_launch_owed_again_and_again_ends_with_a_reason() {
    let mut world = World::new();
    let [first, second] = world.good.clone();
    world.assign(&first, &["A"]).unwrap();
    world.settle("A shows");
    let limit = usize::from(crate::restart_policy::MAX_OWED_LAUNCHES);
    let before = world.launches;
    for _ in 0..2 * limit {
        // The faulty rule: what A shows is never what is wanted.
        let server = world.server();
        let other = if server.desired["A"].project == first.project {
            &second
        } else {
            &first
        };
        server.desired.insert("A".into(), on(other, "A"));
        server.queue_output_launch("A");
        for _ in 0..25 {
            world.step();
        }
    }
    let launched = world.launches - before;
    assert_eq!(launched, limit);
    assert!(world.server().launches.is_empty());
    let shown = world.shows("A").expect("the last picture stays").to_owned();
    let failure = world.server().state.outputs["A"].last_failure.clone();
    let message = failure.and_then(|failure| failure.message).unwrap();
    assert!(message.contains("launches stopped"), "{message}");

    // The user's change starts anew.
    let other = if shown == first.project {
        &second
    } else {
        &first
    };
    world.assign(other, &["A"]).unwrap();
    world.settle("the user's change");
    assert_eq!(world.shows("A"), Some(other.project.as_path()));
}

/// A scene that cannot be loaded or a deleted file ends the root before it
/// opens any output: with an old process on the outputs or with none, the
/// user reads what its receipt said.
#[test]
fn a_root_that_ends_before_its_members_tells_why() {
    for shown in [true, false] {
        let mut world = World::new();
        world.early_refusals = true;
        let [first, _] = world.good.clone();
        world.assign(&first, &["A", "B"]).unwrap();
        world.settle("both show");
        if !shown {
            world.stop(&["A", "B"]).unwrap();
            world.settle("both stopped");
            // Both monitors are known: the plan shares one process again.
            for name in ["A", "B"] {
                world.server().state.shown_connection(name, true);
            }
        }
        let broken = world.broken.clone();
        let before = world.launches;
        world.assign(&broken, &["A", "B"]).unwrap();
        world.settle("the refused wallpaper");
        assert_eq!(world.launches - before, 1);
        assert_eq!(world.shows("A").is_some(), shown);
        let status = world.server().wire_status(&mut Default::default());
        for output in &status.outputs {
            let rejected = output.last_rejected.as_ref().expect("the refusal is told");
            assert_eq!(rejected.message, "the wallpaper cannot be read");
        }
    }
}

/// The same with two outputs that show the same wallpaper on their own.
#[test]
fn a_refused_merge_of_two_showing_outputs_settles() {
    let mut world = World::new();
    let [first, second] = world.good.clone();
    for shown in [[&first, &first], [&first, &second]] {
        world.assign(shown[0], &["A"]).unwrap();
        world.settle("A shows");
        world.assign(shown[1], &["B"]).unwrap();
        world.settle("B shows");
        let broken = world.broken.clone();
        world.assign(&broken, &["A", "B"]).unwrap();
        world.settle("the refused merge");
        assert_eq!(world.shows("A"), Some(shown[0].project.as_path()));
        assert_eq!(world.shows("B"), Some(shown[1].project.as_path()));
    }
}

/// The display goes at every moment of a change. The accepted wallpaper is
/// not to blame, whichever process carries it, whether or not that process
/// says how it ended and whether or not the manager has read the watch: it is
/// never rolled back, and the display that comes back shows it.
fn a_lost_display_refuses_nothing(outputs: &[&str]) {
    use crate::manager_runtime::output_registry::server_tests::played::{report, report_later};
    use wlr_platform::WatchedOutputs;

    let mut unfinished = 0;
    for case in 0..8 {
        let [over, silent, polled] = [1, 2, 4].map(|bit| case & bit != 0);
        for passes in 0..12 {
            let what = format!("over={over} silent={silent} polled={polled} passes={passes}");
            let mut world = World::new();
            let [first, second] = world.good.clone();
            report(world.server(), WatchedOutputs::Connected(Vec::new()));
            world.assign(&first, outputs).unwrap();
            world.settle(&what);
            world.server().events = Default::default();
            world.assign(&second, outputs).unwrap();
            for _ in 0..passes {
                world.step();
            }
            world.server().settle_transactions();
            let shown = !world.ends(outputs[0]).is_empty();
            unfinished += usize::from(!shown);
            let gone = if over {
                WatchedOutputs::SessionOver
            } else {
                WatchedOutputs::CompositorLost
            };
            report_later(world.server(), gone);
            if polled {
                world.server().poll_outputs().unwrap();
            }
            world.lose_display(silent);
            let before = world.launches;
            world.settle_past_backoff(&what);
            world.server().poll_outputs().unwrap();
            assert_eq!(world.launches, before, "{what}: launched on a dead display");
            for name in outputs {
                let server = world.server();
                assert_eq!(
                    server.desired[*name].project, second.project,
                    "{what}: {name}"
                );
                assert!(server.enabled.contains(*name), "{what}: {name}");
            }
            if over {
                // The service leaves with its session.
                continue;
            }
            report(world.server(), WatchedOutputs::Connected(Vec::new()));
            world.settle_past_backoff(&what);
            for name in outputs {
                let shows = world.shows(name);
                let status = || world.fixture.server.status().unwrap();
                assert_eq!(
                    shows,
                    Some(second.project.as_path()),
                    "{what}: {name}: {:#}",
                    status()
                );
                let last = world.ends(name).pop();
                assert_eq!(last, Some(TransactionPhase::Committed), "{what}: {name}");
            }
        }
    }
    assert!(
        unfinished > 24,
        "the change was caught in progress: {unfinished}"
    );
}

#[test]
fn a_lost_display_never_refuses_the_change_of_a_shared_process() {
    a_lost_display_refuses_nothing(&["A", "B"]);
}

#[test]
fn a_lost_display_never_refuses_the_change_of_a_separate_process() {
    a_lost_display_refuses_nothing(&["A"]);
}

/// A and B share a process, C joins them. While the process of all three
/// prepares, A is removed and the shared one dies. The next `start` has
/// nothing to show on A, so it owes A no change.
///
/// A known defect: it does, and that change never ends. Drop `should_panic`
/// with its repair.
#[test]
#[should_panic(expected = "start owes the removed A a change")]
fn a_start_owes_nothing_to_an_output_removed_while_its_change_prepared() {
    let mut world = World::new();
    let [first, _] = world.good.clone();
    world.assign(&first, &["A", "B"]).unwrap();
    world.settle("A and B share");
    let shared = world.server().groups["auto-1"].worker.owned.id();
    world.assign(&first, &["A", "C"]).unwrap();
    for _ in 0..3 {
        world.step();
    }
    assert!(world.server().group_candidates.contains_key("auto-1"));
    world.remove(&["A"]).unwrap();
    world.end(shared, rustix::process::Signal::TERM);
    world.settle_past_backoff("the shared process died");
    assert!(world.shows("B").is_some() && world.shows("C").is_some());
    assert!(!world.server().rejections.owes("A"), "the removal ended it");
    world.start().unwrap();
    world.settle_past_backoff("the start");
    assert!(
        !world.server().rejections.owes("A"),
        "start owes the removed A a change"
    );
}

/// Another wallpaper replaces a shared one, and the process on its way out ends
/// with an error, as with a compositor that does not answer it. The new one
/// shows: nothing is wrong with the manager, and the next change goes through.
#[test]
fn the_bad_end_of_a_replaced_process_is_no_error_of_the_manager() {
    for asked_to_stop in [false, true] {
        replaced_process_ends_badly(asked_to_stop);
    }
}

/// `asked_to_stop`: the root itself was, not only its members.
fn replaced_process_ends_badly(asked_to_stop: bool) {
    let mut world = World::new();
    let [first, second] = world.good.clone();
    world.assign(&first, &["A", "B"]).unwrap();
    world.settle("both show");
    let old = world.server().groups["auto-1"].worker.owned.id();
    world.assign(&second, &["A", "B"]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let leaving = |world: &mut World| {
        let mut groups = world.server().groups.values();
        groups.any(|group| {
            let asked = group.members.iter().all(|member| member.stop_requested);
            group.worker.owned.id() == old && asked && (group.stopping || !asked_to_stop)
        })
    };
    while !leaving(&mut world) {
        assert!(Instant::now() < deadline, "the old process stays");
        world.step();
    }
    world.end(old, rustix::process::Signal::KILL);
    while world
        .server()
        .groups
        .values()
        .any(|group| group.worker.owned.id() == old)
    {
        assert!(Instant::now() < deadline, "the old process is held");
        world.server().poll().expect("no error of the manager");
        world.step();
    }
    world.settle("the second wallpaper");
    for name in ["A", "B"] {
        assert_eq!(world.shows(name), Some(second.project.as_path()), "{name}");
        assert!(!world.server().output_requires_recovery(name), "{name}");
    }
    world.assign(&first, &["A"]).unwrap();
    world.settle("the next change");
    assert_eq!(world.shows("A"), Some(first.project.as_path()));
}

#[path = "storm_stories.rs"]
mod stories;
