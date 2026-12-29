//! GPU-free protocol parity for `OutputControl::Single`. Each scenario runs
//! through a [`Member`] with a single control and through [`Window`], which
//! models the former Scene/Video window's `WorkerControl` calls in order.
//! Both must send the manager the same events and return the same answers.
use super::*;
use crate::manager::{Ticket, WorkerControl};
use crate::shared_host::single::{SingleControl, worker};
use serde_json::{Value, json};
use std::sync::mpsc::Receiver;

const TICKET: Ticket = Ticket {
    request: 7,
    connection: 3,
};

fn binding(width: u32, height: u32, geometry: u64) -> wlr_platform::VisualBinding {
    crate::manager_visual::binding(&json!({"connection":1,"surface":1,"geometry":geometry,
        "physical":[width,height],"logical":[width,height],"scale120":120}))
    .expect("synthetic visual identity, not native proof")
}

fn surface(width: u32, height: u32) -> wlr_platform::SurfaceSize {
    binding(width, height, 1).size
}

#[derive(Clone, Copy, Debug)]
enum Step {
    /// The platform (re)delivers the surface's visual binding.
    Bind(wlr_platform::VisualBinding),
    /// One `update` with the source ready or not, of media generation.
    Update {
        ready: bool,
        generation: Option<u64>,
    },
    /// The platform resizes the surface.
    Resize(wlr_platform::SurfaceSize),
    /// The picture on the surface answers the manager's confirmation.
    Stands,
    /// One native present of the current content.
    Present,
    Interval(Duration),
    /// A manager command at the worker's current sequence.
    Command(Manager),
    TakeWithdrawal,
    Fence,
    Withdrawn,
    /// The manager detached the hosted sound.
    DetachAudio,
    /// The surface lifetime ends.
    Retire,
}

#[derive(Clone, Copy, Debug)]
enum Manager {
    Activate,
    Confirm,
    PermitAudio,
    Withdraw,
    Pause,
    Resume,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Done,
    Failed,
    Withdrawal(Option<wlr_platform::VisualWithdrawalRequest>),
    Fence(wlr_platform::VisualFence),
}

fn outcome<T, E>(result: Result<T, E>) -> Outcome {
    result.map_or(Outcome::Failed, |_| Outcome::Done)
}

fn command(control: &WorkerControl, command: Manager, bound: Option<wlr_platform::VisualBinding>) {
    let sequence = control.submission_identity().0;
    let value = match command {
        Manager::Activate => json!({"command":"activate","sequence":sequence}),
        Manager::Confirm => {
            json!({"command":"confirm-active","sequence":sequence,"confirmation":1})
        }
        Manager::PermitAudio => json!({"command":"permit-audio","sequence":sequence}),
        Manager::Withdraw => json!({"command":"withdraw-visual","sequence":sequence,
            "withdrawal":crate::manager_visual::request_value(request(bound))}),
        Manager::Pause | Manager::Resume => json!({"command":"desktop-pause","policy":{
            "request":TICKET.request,"sequence":sequence,
            "revision":if matches!(command, Manager::Pause) { 1 } else { 2 },
            "paused":matches!(command, Manager::Pause),"cap":null,"members":null,"muted":false}}),
    };
    control
        .command_for_test(&value)
        .expect("manager command accepted");
}

fn request(bound: Option<wlr_platform::VisualBinding>) -> wlr_platform::VisualWithdrawalRequest {
    wlr_platform::VisualWithdrawalRequest {
        sequence: 11,
        expected: bound.expect("withdrawal of a bound surface"),
    }
}

fn receipt(
    request: wlr_platform::VisualWithdrawalRequest,
) -> wlr_platform::VisualWithdrawalReceipt {
    wlr_platform::VisualWithdrawalReceipt {
        request,
        binding: request.expected,
    }
}

/// The former Scene/Video window's managed calls in order (`managed`,
/// `prepare_managed_frame`, `visual_state`, `resize`,
/// `present`, `fence_visual`, `visual_withdrawn`,
/// `frame_interval_changed`, `shutdown`).
struct Window {
    control: WorkerControl,
    scene_fence_capable: bool,
    bound: Option<wlr_platform::VisualBinding>,
    identity: Option<Option<u64>>,
    size: [u32; 2],
    fenced: bool,
    withdrawal: Option<wlr_platform::VisualWithdrawalRequest>,
}

impl Window {
    fn new(control: WorkerControl, scene_fence_capable: bool, size: [u32; 2]) -> Self {
        control.geometry_changed(None).expect("managed presenter");
        Self {
            control,
            scene_fence_capable,
            bound: None,
            identity: None,
            size,
            fenced: false,
            withdrawal: None,
        }
    }

    fn supported(&self) -> bool {
        worker::fence_supported(&self.control, self.scene_fence_capable)
    }

    fn step(&mut self, step: Step) -> Outcome {
        let control = &self.control;
        match step {
            Step::Bind(binding) => {
                self.bound = Some(binding);
                outcome(control.visual_state(binding, self.supported()))
            }
            Step::Update { ready, generation } => {
                if self.fenced || control.desktop_paused() {
                    return Outcome::Done;
                }
                if worker::source_changed(&mut self.identity, generation) {
                    control
                        .geometry_changed(worker::restated(self.bound, None, self.supported()))
                        .expect("source configure");
                }
                if control.needs_preparation() && ready {
                    let [width, height] = self.size;
                    return outcome(control.prepared(width, height, (width * height * 4) as usize));
                }
                Outcome::Done
            }
            Step::Resize(size) => {
                let requested = [size.physical.width, size.physical.height];
                if self.size == requested {
                    return Outcome::Done;
                }
                self.size = requested;
                outcome(control.geometry_changed(worker::restated(
                    self.bound,
                    Some(size),
                    self.supported(),
                )))
            }
            Step::Stands => outcome(control.picture_stands()),
            Step::Present => {
                let submission = control.submission_identity();
                outcome(control.first_present_submitted(submission))
            }
            Step::Interval(interval) => outcome(control.frame_interval(interval)),
            Step::Command(command_step) => {
                self::command(control, command_step, self.bound);
                Outcome::Done
            }
            Step::TakeWithdrawal => {
                let taken = control.take_visual_withdrawal();
                self.withdrawal = self.withdrawal.or(taken);
                Outcome::Withdrawal(taken)
            }
            Step::Fence => {
                self.fenced = true;
                worker::fence(
                    control,
                    self.withdrawal.expect("delivered request"),
                    self.scene_fence_capable,
                )
                .map_or(Outcome::Failed, Outcome::Fence)
            }
            Step::Withdrawn => outcome(
                control.visual_withdrawn(receipt(self.withdrawal.expect("delivered request"))),
            ),
            Step::DetachAudio => {
                control.detach_controller_audio();
                Outcome::Done
            }
            Step::Retire => {
                control.native_retiring();
                outcome(control.native_retired(true))
            }
        }
    }
}

/// The same scenario through a variant-B member with a single control and
/// the presenter steps that drive it (`SharedOutputPresenter`).
struct Single {
    member: Member,
    control: WorkerControl,
    source: SharedSource,
    size: [u32; 2],
    bound: Option<wlr_platform::VisualBinding>,
    withdrawal: Option<wlr_platform::VisualWithdrawalRequest>,
}

fn source() -> SharedSource {
    SharedSource::new(SourceCore::new(super::super::source::SourceSetup {
        started: Instant::now(),
        mode: crate::presentation::Mode::Source,
        management: None,
        control: None,
        properties: None,
        measurement: None,
        caps: vec![60],
        signals: Arc::new(super::super::source::SourceSignals::default()),
        rate: wlr_control::protocol::PlaybackRate::NORMAL,
        clock: super::super::single::ClockPolicy::GROUP,
    }))
}

impl Single {
    fn new(control: WorkerControl, scene_fence_capable: bool, size: [u32; 2]) -> Self {
        let source = source();
        source.join(0).expect("participant");
        let member = Member::new(
            0,
            Some(OutputControl::Single(SingleControl::new(
                control.clone(),
                scene_fence_capable,
            ))),
            None,
            None,
            StopToken::default(),
        )
        .expect("single member");
        Self {
            member,
            control,
            source,
            size,
            bound: None,
            withdrawal: None,
        }
    }

    fn lane(&self) -> LaneSample {
        LaneSample {
            lifetime: self.member.lifetime,
            generation: self.member.generation,
            demand: self.member.demand,
            publication: [1, 1],
        }
    }

    fn step(&mut self, step: Step) -> Outcome {
        let member = &mut self.member;
        match step {
            Step::Bind(binding) => {
                self.bound = Some(binding);
                outcome(member.visual_state(binding))
            }
            Step::Update { ready, generation } => {
                member.observe_policy();
                member.ready = ready && !member.fenced && !member.retired;
                member.source_generation = generation;
                outcome(member.prepare(self.size))
            }
            Step::Resize(size) => {
                let requested = [size.physical.width, size.physical.height];
                if let Err(error) = member.resized() {
                    return outcome(Err::<(), _>(error));
                }
                if self.size == requested {
                    return Outcome::Done;
                }
                self.size = requested;
                outcome(member.geometry_changed(size))
            }
            Step::Stands => outcome(member.confirm()),
            Step::Present => {
                let lane = self.lane();
                let member = &mut self.member;
                match member.freeze(lane) {
                    Some(context) => outcome(super::tests::presented(member, lane, true, context)),
                    None => Outcome::Failed,
                }
            }
            Step::Interval(interval) => {
                member.frame_interval_changed(interval);
                Outcome::Done
            }
            Step::Command(command_step) => {
                self::command(&self.control, command_step, self.bound);
                Outcome::Done
            }
            Step::TakeWithdrawal => {
                let taken = member.take_withdrawal();
                self.withdrawal = self.withdrawal.or(taken);
                Outcome::Withdrawal(taken)
            }
            Step::Fence => member
                .fence(self.withdrawal.expect("delivered request"))
                .map_or(Outcome::Failed, Outcome::Fence),
            Step::Withdrawn => {
                outcome(member.withdrawn(receipt(self.withdrawal.expect("delivered request"))))
            }
            Step::DetachAudio => {
                self.control.detach_controller_audio();
                Outcome::Done
            }
            Step::Retire => outcome(detach(member, &self.source)),
        }
    }
}

struct Run {
    events: Vec<Value>,
    outcomes: Vec<Outcome>,
}

fn worker(hosted_audio: bool) -> (WorkerControl, Receiver<Value>) {
    let (control, events) = WorkerControl::for_test(TICKET);
    control.set_controller_audio(hosted_audio);
    (control, events)
}

struct Scenario {
    name: &'static str,
    hosted_audio: bool,
    scene_fence_capable: bool,
    steps: Vec<Step>,
}

fn run_window(scenario: &Scenario) -> Run {
    let (control, events) = worker(scenario.hosted_audio);
    let mut window = Window::new(control, scenario.scene_fence_capable, [8, 4]);
    let outcomes = scenario
        .steps
        .iter()
        .map(|step| window.step(*step))
        .collect();
    Run {
        events: events.try_iter().collect(),
        outcomes,
    }
}

fn run_single(scenario: &Scenario) -> Run {
    let (control, events) = worker(scenario.hosted_audio);
    let mut single = Single::new(control, scenario.scene_fence_capable, [8, 4]);
    let outcomes = scenario
        .steps
        .iter()
        .map(|step| single.step(*step))
        .collect();
    Run {
        events: events.try_iter().collect(),
        outcomes,
    }
}

fn names(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .map(|event| {
            let name = event["event"].as_str().expect("event name");
            match event["sequence"].as_u64() {
                Some(sequence) => format!("{name}@{sequence}"),
                None => name.to_owned(),
            }
        })
        .collect()
}

fn scenarios() -> Vec<Scenario> {
    use Step::*;
    let small = binding(8, 4, 1);
    let large = binding(16, 8, 2);
    let ready = Update {
        ready: true,
        generation: None,
    };
    vec![
        Scenario {
            name: "managed Scene start: configure, prepare, activate, confirm, audio",
            hosted_audio: true,
            scene_fence_capable: true,
            steps: vec![
                Bind(small),
                Update {
                    ready: false,
                    generation: None,
                },
                ready,
                Command(Manager::Activate),
                Present,
                Command(Manager::Confirm),
                Stands,
                Stands,
                Command(Manager::PermitAudio),
                Present,
                Interval(Duration::from_millis(16)),
                Interval(Duration::from_millis(16)),
            ],
        },
        Scenario {
            name: "resize restates only a binding of the new size",
            hosted_audio: false,
            scene_fence_capable: true,
            steps: vec![
                Bind(small),
                ready,
                Resize(surface(16, 8)),
                Bind(large),
                ready,
                Resize(surface(16, 8)),
                Resize(surface(8, 4)),
                Resize(surface(16, 8)),
                ready,
            ],
        },
        Scenario {
            name: "a new Video media generation prepares again",
            hosted_audio: true,
            scene_fence_capable: false,
            steps: vec![
                Update {
                    ready: true,
                    generation: Some(1),
                },
                Update {
                    ready: true,
                    generation: Some(1),
                },
                Update {
                    ready: true,
                    generation: Some(2),
                },
                Command(Manager::Activate),
                Present,
            ],
        },
        Scenario {
            name: "a desktop pause defers preparation",
            hosted_audio: false,
            scene_fence_capable: true,
            steps: vec![
                Command(Manager::Pause),
                ready,
                Command(Manager::Resume),
                ready,
            ],
        },
        Scenario {
            name: "withdrawal of a hosted Scene on a fence-capable surface is fenced",
            hosted_audio: true,
            scene_fence_capable: true,
            steps: vec![
                Bind(small),
                ready,
                Command(Manager::Activate),
                Present,
                Command(Manager::Withdraw),
                TakeWithdrawal,
                TakeWithdrawal,
                Fence,
                Withdrawn,
            ],
        },
        Scenario {
            name: "a Scene still advertises and fences after hosted sound is detached",
            hosted_audio: true,
            scene_fence_capable: true,
            steps: vec![
                Bind(small),
                ready,
                Command(Manager::Withdraw),
                DetachAudio,
                Bind(small),
                TakeWithdrawal,
                Fence,
            ],
        },
        Scenario {
            name: "the surface lifetime retires the native source",
            hosted_audio: false,
            scene_fence_capable: false,
            steps: vec![
                Bind(small),
                ready,
                Command(Manager::Activate),
                Present,
                Retire,
            ],
        },
        Scenario {
            name: "a managed Scene with no hosted sound can fence",
            hosted_audio: false,
            scene_fence_capable: true,
            steps: vec![
                Bind(small),
                ready,
                Command(Manager::Withdraw),
                TakeWithdrawal,
                Fence,
            ],
        },
    ]
}

/// The single output sends the reference events in order and returns the
/// same answers to the platform.
#[test]
fn single_output_speaks_the_window_presenter_worker_protocol() {
    for scenario in scenarios() {
        let window = run_window(&scenario);
        let single = run_single(&scenario);
        assert_eq!(
            single.events,
            window.events,
            "{}: single {:?} != window {:?}",
            scenario.name,
            names(&single.events),
            names(&window.events)
        );
        assert_eq!(single.outcomes, window.outcomes, "{}", scenario.name);
    }
}

#[test]
fn single_hosted_scene_stays_alive_after_visual_withdrawal() {
    let (control, events) = worker(true);
    let mut single = Single::new(control, true, [8, 4]);
    let binding = binding(8, 4, 1);
    for step in [
        Step::Bind(binding),
        Step::Update {
            ready: true,
            generation: None,
        },
        Step::Command(Manager::Activate),
        Step::Present,
        Step::Command(Manager::Withdraw),
    ] {
        assert_eq!(single.step(step), Outcome::Done, "{step:?}");
    }
    assert_eq!(
        single.step(Step::TakeWithdrawal),
        Outcome::Withdrawal(Some(request(Some(binding))))
    );
    assert_eq!(
        single.step(Step::Fence),
        Outcome::Fence(wlr_platform::VisualFence::Fenced)
    );
    let _ = events.try_iter().count();

    assert_eq!(single.step(Step::Withdrawn), Outcome::Done);
    assert!(single.member.fenced);
    assert!(
        !single.member.output_stop.is_stopped(),
        "the manager stops the independent worker after the audio cut"
    );
    let withdrawal_events: Vec<_> = events.try_iter().collect();
    assert_eq!(names(&withdrawal_events), ["visual-withdrawn@2"]);
}

/// The oracle itself, pinned to the protocol the manager expects for a
/// managed Scene start, so a wrong oracle cannot pass the comparison.
#[test]
fn managed_start_sends_the_expected_worker_events() {
    let scenarios = scenarios();
    let start = run_single(&scenarios[0]);
    assert_eq!(
        names(&start.events),
        [
            "configuring@1",
            "visual-state@1",
            // The first look at the source starts its own sequence and
            // restates the binding, as `prepare_managed_frame` does.
            "configuring@2",
            "visual-state@2",
            "prepared@2",
            "first-present-submitted@2",
            "first-present-submitted@2",
            "audio-permitted@2",
            "frame-interval",
            "frame-interval",
        ]
    );
    let confirmations: Vec<_> = start
        .events
        .iter()
        .filter(|event| event["event"] == "first-present-submitted")
        .map(|event| event["confirmation"].as_u64())
        .collect();
    assert_eq!(confirmations, [Some(0), Some(1)]);
    assert!(
        start
            .outcomes
            .iter()
            .all(|outcome| *outcome == Outcome::Done)
    );
    let prepared = &start.events[4];
    assert_eq!(
        (
            &prepared["width"],
            &prepared["height"],
            &prepared["rgba_bytes"]
        ),
        (&json!(8), &json!(4), &json!(128))
    );

    let fenced = run_single(&scenarios[4]);
    assert_eq!(
        fenced.outcomes[5..],
        [
            Outcome::Withdrawal(Some(request(Some(binding(8, 4, 1))))),
            Outcome::Withdrawal(None),
            Outcome::Fence(wlr_platform::VisualFence::Fenced),
            Outcome::Done,
        ]
    );
    assert_eq!(
        names(&fenced.events).last().map(String::as_str),
        Some("visual-withdrawn@2")
    );
    for (index, bindings) in [(5, 3), (7, 2)] {
        let run = run_single(&scenarios[index]);
        let advertised: Vec<_> = run
            .events
            .iter()
            .filter(|event| event["event"] == "visual-state")
            .map(|event| event["supported"].as_bool())
            .collect();
        assert_eq!(
            advertised,
            vec![Some(true); bindings],
            "{}",
            scenarios[index].name
        );
        assert_eq!(
            run.outcomes.last(),
            Some(&Outcome::Fence(wlr_platform::VisualFence::Fenced)),
            "{}",
            scenarios[index].name,
        );
    }
    let retired = run_single(&scenarios[6]);
    assert_eq!(
        names(&retired.events).last().map(String::as_str),
        Some("waiting-for-output")
    );
}

fn single(hosted_audio: bool) -> (Member, WorkerControl, Receiver<Value>) {
    let (control, events) = worker(hosted_audio);
    let member = Member::new(
        0,
        Some(OutputControl::Single(SingleControl::new(
            control.clone(),
            true,
        ))),
        None,
        None,
        StopToken::default(),
    )
    .expect("single member");
    (member, control, events)
}

/// The member receives the manager's pause, cap and activation state. An
/// independent worker registers no member waker.
#[test]
fn single_control_reads_the_worker_policy_and_permission() {
    let (mut member, control, _events) = single(false);
    let output = member.control.as_ref().expect("managed");
    assert!(
        output
            .register_waker(std::task::Waker::noop().clone())
            .expect("no member waker")
            .is_none()
    );
    assert_eq!(output.submission_identity(), Some((1, 0)));
    assert!(output.needs_preparation());
    assert!(!output.presentation_allowed());
    output.prepared([8, 4], 128).expect("prepared receipt");
    assert!(!output.needs_preparation());
    command(&control, Manager::Activate, None);
    assert!(output.presentation_allowed());
    assert_eq!(output.desktop_cap(), None);
    assert!(!output.desktop_paused());
    control
        .command_for_test(&json!({"command":"desktop-pause","policy":{
            "request":TICKET.request,"sequence":1,"revision":1,
            "paused":false,"cap":15,"members":null,"muted":false}}))
        .expect("reduce policy");
    assert_eq!(member.desktop_cap(), Some(15));
    control
        .command_for_test(&json!({"command":"desktop-pause","policy":{
            "request":TICKET.request,"sequence":1,"revision":2,
            "paused":true,"cap":null,"members":null,"muted":false}}))
        .expect("pause policy");
    assert!(member.observe_policy());
    assert!(member.desktop_paused);
}

/// With the monitor off the compositor asks for no second frame. The manager
/// confirms the change, and the picture on the surface answers.
#[test]
fn the_standing_picture_answers_the_confirmation_without_another_frame() {
    let (mut member, control, events) = single(true);
    member.ready = true;
    member.continuous = true;
    member.prepare([8, 4]).expect("prepared");
    command(&control, Manager::Activate, None);
    assert!(!member.confirm().expect("nothing on the surface yet"));
    show(&mut member);
    let _ = events.try_iter().count();

    command(&control, Manager::Confirm, None);
    assert!(member.confirm().expect("the picture stands"));
    assert!(!member.confirm().expect("once per confirmation"));
    assert_eq!(presents(&events), [(2, 1)]);
    command(&control, Manager::PermitAudio, None);
    assert!(
        member.report_present(None).is_err(),
        "a present needs a frozen submission"
    );
}

/// The pause of an idle desktop can come between the first frame and the
/// confirmation. The picture is there all the same.
#[test]
fn a_paused_picture_answers_the_confirmation() {
    let (mut member, control, events) = single(true);
    member.ready = true;
    member.prepare([8, 4]).expect("prepared");
    command(&control, Manager::Activate, None);
    show(&mut member);
    command(&control, Manager::Pause, None);
    assert!(member.observe_policy() && !member.presentation_allowed());
    let _ = events.try_iter().count();
    command(&control, Manager::Confirm, None);
    assert!(member.confirm().expect("the picture stands"));
    assert_eq!(presents(&events), [(2, 1)]);
}

/// A page that reloads with the monitor off prepares again under the picture it
/// had; the manager's deadline for it must not end the wallpaper.
#[test]
fn the_standing_picture_answers_for_a_source_prepared_again() {
    let (mut member, control, events) = single(false);
    member.ready = true;
    member.source_generation = Some(1);
    member.prepare([8, 4]).expect("prepared");
    command(&control, Manager::Activate, None);
    show(&mut member);
    command(&control, Manager::Confirm, None);
    assert!(member.confirm().expect("confirmed"));
    command(&control, Manager::PermitAudio, None);
    let _ = events.try_iter().count();

    member.source_generation = Some(2);
    member.ready = false;
    member.prepare([8, 4]).expect("a new sequence");
    assert!(!member.confirm().expect("not prepared yet"));
    member.ready = true;
    member.prepare([8, 4]).expect("prepared again");
    assert!(member.confirm().expect("the picture stands"));
    assert_eq!(presents(&events), [(3, 1)]);
}

/// New images hold nothing: the confirmation waits for their first frame.
#[test]
fn a_configured_surface_answers_only_with_its_own_frame() {
    let (mut member, control, events) = single(true);
    member.ready = true;
    member.prepare([8, 4]).expect("prepared");
    command(&control, Manager::Activate, None);
    show(&mut member);
    let _ = events.try_iter().count();
    member.resized().expect("new images of the same size");
    command(&control, Manager::Confirm, None);
    assert!(!member.confirm().expect("no picture yet"));
    assert!(member.frame_pending());
    assert!(presents(&events).is_empty());
    show(&mut member);
    assert_eq!(presents(&events), [(2, 1)]);
}

/// An idle display thread has no frame and no deadline to wake it with the
/// monitor off: the confirmation wakes it.
#[test]
fn a_confirmation_wakes_the_display() {
    struct Count(AtomicU64);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }
    let (mut member, control, _events) = single(true);
    member.ready = true;
    member.prepare([8, 4]).expect("prepared");
    command(&control, Manager::Activate, None);
    show(&mut member);
    let count = Arc::new(Count(AtomicU64::new(0)));
    let _registration = control.register_presentation_waker(Waker::from(Arc::clone(&count)));
    command(&control, Manager::Confirm, None);
    assert_eq!(count.0.load(Ordering::Acquire), 1);
}

/// One native present of the current content.
fn show(member: &mut Member) {
    let lane = LaneSample {
        lifetime: member.lifetime,
        generation: member.generation,
        demand: member.demand,
        publication: [1, 1],
    };
    let frozen = member.freeze(lane).expect("allowed");
    super::tests::presented(member, lane, true, frozen).expect("presented");
}

/// The submission identities reported since the last look.
fn presents(events: &Receiver<Value>) -> Vec<(u64, u64)> {
    events
        .try_iter()
        .filter(|event| event["event"] == "first-present-submitted")
        .map(|event| {
            (
                event["sequence"].as_u64().expect("sequence"),
                event["confirmation"].as_u64().expect("confirmation"),
            )
        })
        .collect()
}

/// An unclean surface end reports an unclean native retirement.
#[test]
fn single_unclean_retirement_is_reported_unclean() {
    let (window, window_events) = worker(false);
    window.factory_enter().expect("source preparing");
    window.geometry_changed(None).expect("managed presenter");
    window.native_retiring();
    window.native_retired(false).expect("retired");
    window.finish(&Ok(())).expect("worker retired");

    let (control, events) = worker(false);
    control.factory_enter().expect("source preparing");
    let member = Member::new(
        0,
        Some(OutputControl::Single(SingleControl::new(
            control.clone(),
            true,
        ))),
        None,
        None,
        StopToken::default(),
    )
    .expect("single member");
    let output = member.control.as_ref().expect("managed");
    output.retiring();
    output.unbound(false).expect("unbound");
    control.finish(&Ok(())).expect("worker retired");
    let single: Vec<Value> = events.try_iter().collect();
    assert_eq!(single, window_events.try_iter().collect::<Vec<_>>());
    assert_eq!(
        single.last().map(|event| &event["clean"]),
        Some(&json!(false))
    );
}

fn single_after_confirmed_present() -> (Single, Receiver<Value>) {
    let (control, events) = worker(false);
    control.factory_enter().expect("source preparing");
    let mut single = Single::new(control, false, [8, 4]);
    for step in [
        Step::Bind(binding(8, 4, 1)),
        Step::Update {
            ready: true,
            generation: Some(1),
        },
        Step::Command(Manager::Activate),
        Step::Present,
        Step::Command(Manager::Confirm),
        Step::Present,
    ] {
        assert_eq!(single.step(step), Outcome::Done, "{step:?}");
    }
    let startup: Vec<_> = events.try_iter().collect();
    assert!(startup.iter().any(|event| event["event"] == "prepared"));
    let confirmed = startup.last().expect("confirmed presentation receipt");
    assert_eq!(confirmed["event"], "first-present-submitted");
    assert_eq!(confirmed["confirmation"].as_u64(), Some(1));
    (single, events)
}

#[test]
fn single_final_retirement_after_failure_does_not_report_output_loss() {
    let (mut single, events) = single_after_confirmed_present();
    single
        .member
        .control
        .as_ref()
        .expect("managed output")
        .final_retirement();
    assert_eq!(single.step(Step::Retire), Outcome::Done);
    single
        .control
        .finish(&Err(anyhow::anyhow!("video timeout: reaping decoder")))
        .expect("worker retired");

    let retired: Vec<_> = events.try_iter().collect();
    assert_eq!(names(&retired), ["retired"]);
    assert_eq!(
        retired.last().map(|event| &event["clean"]),
        Some(&json!(true))
    );
    assert_eq!(retired[0]["error"], "video timeout: reaping decoder");
}

#[test]
fn single_output_removal_still_reports_waiting_for_output() {
    let (mut single, events) = single_after_confirmed_present();
    assert_eq!(single.step(Step::Retire), Outcome::Done);
    let detached: Vec<_> = events.try_iter().collect();
    assert_eq!(names(&detached), ["waiting-for-output"]);
}

/// An independent output's surface-local pointer reaches its scene while
/// input runs. Passthrough and the visual fence suppress events, and
/// cancellation drops the sample. A target that cannot
/// deliver the input (X11) is reported to the manager once, at binding.
#[test]
fn single_pointer_input_follows_the_window_presenter_policy() {
    let event = wlr_platform::SurfaceInputEvent::Geometry(wlr_platform::SurfaceInputGeometry {
        identity: wlr_platform::SurfaceInputIdentity {
            generation: 1,
            geometry_revision: 1,
        },
        size: surface(8, 4),
    });
    let passthrough = Member::new(0, None, None, None, StopToken::default()).expect("member");
    assert_eq!(passthrough.pointer_event(event), None);

    let (control, events) = worker(true);
    let cancel = StopToken::default();
    let mut member = Member::new(
        0,
        Some(OutputControl::Single(SingleControl::new(
            control.clone(),
            true,
        ))),
        Some(control.clone()),
        None,
        StopToken::default(),
    )
    .expect("single member")
    .with_pointer(Some(cancel.clone()), Some("x11 click-through"));
    assert_eq!(member.pointer_event(event), Some(Some(event)));
    member.visual_state(binding(8, 4, 1)).expect("bound");
    member.visual_state(binding(8, 4, 1)).expect("bound again");
    let reports: Vec<Value> = events
        .try_iter()
        .filter(|event| event["event"] == "pointer-input")
        .collect();
    assert_eq!(
        reports,
        [json!({
            "event": "pointer-input",
            "request": TICKET.request,
            "connection": TICKET.connection,
            "state": "unavailable",
            "reason": "x11 click-through"
        })]
    );
    cancel.stop();
    assert_eq!(member.pointer_event(event), Some(None), "sample dropped");
    member.ready = true;
    member.prepare([8, 4]).expect("prepared");
    command(&control, Manager::Withdraw, Some(binding(8, 4, 1)));
    let request = member.take_withdrawal().expect("withdrawal request");
    member.fence(request).expect("fenced");
    assert_eq!(member.pointer_event(event), None, "fenced surface");
}

/// The manager's answer to a first present reaches the source: a submission
/// identity frozen before a new configure sequence is not accepted; the
/// current one, prepared and activated, is.
#[test]
fn single_first_present_acceptance_reaches_the_source() {
    let (mut member, control, _events) = single(false);
    member.ready = true;
    member.source_generation = Some(1);
    member.prepare([8, 4]).expect("prepared");
    command(&control, Manager::Activate, None);
    let lane = LaneSample {
        lifetime: member.lifetime,
        generation: member.generation,
        demand: member.demand,
        publication: [1, 1],
    };
    let stale = member.freeze(lane).expect("allowed");
    // The source changed before the present: a new configure sequence.
    member.source_generation = Some(2);
    member.prepare([8, 4]).expect("prepared again");
    assert!(
        !member.report_present(stale).expect("reported"),
        "an identity of the previous sequence"
    );
    command(&control, Manager::Activate, None);
    let current = member.freeze(lane).expect("allowed");
    assert!(member.report_present(current).expect("reported"));
}

/// An independent output reports its X11 desktop profile to the manager
/// status; an unmanaged output has no one to tell.
#[test]
fn single_desktop_stacking_reaches_the_worker_status() {
    let stacking = wlr_platform::DesktopStacking {
        manager: Some(wlr_platform::DesktopManager::Xfdesktop),
        rule: wlr_platform::StackingRule::AboveManager,
        held: true,
        budget_spent: false,
    };
    Member::new(0, None, None, None, StopToken::default())
        .expect("unmanaged member")
        .desktop_stacking_changed(stacking);
    let (member, _control, events) = single(false);
    member.desktop_stacking_changed(stacking);
    let reports: Vec<Value> = events
        .try_iter()
        .filter(|event| event["event"] == "desktop-stacking")
        .collect();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["manager"], "xfdesktop");
    assert_eq!(reports[0]["rule"], "above-manager");
}
