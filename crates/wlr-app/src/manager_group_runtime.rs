//! One Shared process's source owner and addressed native members.
use super::doubt::Doubt;
use super::*;
#[cfg(test)]
use crate::config::shared::SharedConfig;
use crate::config::{RuntimeConfig, shared::GroupSpecification};
use crate::manager::OutputRecoveryRequired;
#[cfg(test)]
use crate::manager::group_control::LaneSample;
use crate::manager::group_control::{
    ExpectedGroup, ExpectedMember, FrameContext, GroupGeneration, Matched, MemberAddress,
    MemberEvent, Message, PresentStep, SentFrame,
};
use std::sync::{Arc, Mutex};
use std::task::Waker;

#[path = "manager_group_activation.rs"]
mod activation;
#[path = "manager_group_transitions.rs"]
pub(crate) mod transitions;

#[path = "manager_output_owners.rs"]
pub(super) mod output_owners;

#[path = "manager_group_status.rs"]
mod status;
#[cfg(test)]
use status::member_wire_stage;
pub(crate) use transitions::{Intent, Launch};

/// A Shared process cannot show its content, found only after preparing it:
/// uniforms that depend on the output, a scripted constant without its live
/// program, a script host the shared source does not run (decision
/// `shared/auto-topology`, transition 7). The content is fine as separate
/// processes; the root reports this kind in its retirement receipt
/// ([`SHARED_CONTENT_REFUSAL`]) and the manager separates the outputs instead
/// of failing them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SharedContentRefusal(pub(crate) String);
impl std::fmt::Display for SharedContentRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "content unfit for a Shared process: {}", self.0)
    }
}
impl std::error::Error for SharedContentRefusal {}

/// `refusal` of a root's `retired` receipt whose error is a
/// [`SharedContentRefusal`].
pub(crate) const SHARED_CONTENT_REFUSAL: &str = "shared-content";

/// The refusal kind of a worker result for its `retired` receipt.
pub(crate) fn refusal_kind(result: &Result<()>) -> Option<&'static str> {
    result
        .as_ref()
        .err()?
        .chain()
        .any(|cause| cause.is::<SharedContentRefusal>())
        .then_some(SHARED_CONTENT_REFUSAL)
}

/// `ensure!` for a content check of [`PreparedSource::new`].
fn shareable(condition: bool, reason: impl FnOnce() -> String) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(SharedContentRefusal(reason()).into())
    }
}

/// Owns the exact CPU-prepared closure consumed by SceneProducer. There is no
/// path/ID admission and no independent reopen between profile and consumption.
pub(crate) struct PreparedSource {
    scene: wlr_content::Scene,
}
impl PreparedSource {
    /// `live_scripts`: the process runs the scene's live SceneScript, which
    /// writes its scripted material constants (`constant_script`) into the one
    /// shared renderer (decision `shared/live-scenescript-in-shared`).
    pub(crate) fn new(scene: wlr_content::Scene, live_scripts: bool) -> Result<Self> {
        // Parallax is allowed: a group passes pointer input through, so the
        // camera rests at the centre on every output, exactly as in an
        // independent passthrough session (decision `video/parallax-in-shared-passthrough`).
        shareable(scene.property_modules.len() <= 1, || {
            "shared source supports one existing tint script host".into()
        })?;
        for module in &scene.property_modules {
            // The supported VM exposes one value and group clock, no output,
            // pointer or geometry capability. Tint is the only typed target.
            let wlr_content::Vec3Target::TintColor { image, effect } = module.target;
            shareable(
                matches!(scene.images.get(image).and_then(|image|image.effects.get(effect)),Some(wlr_content::ImageEffect::Tint(tint)) if tint.slot==Some(module.slot)),
                || "script target is not the prepared global tint slot".into(),
            )?;
        }
        for image in &scene.images {
            if let wlr_content::ImageSource::AuthoredBase(pass) = &image.source {
                global_pass(pass, live_scripts)?;
            }
            for effect in &image.effects {
                match effect {
                    wlr_content::ImageEffect::AuthoredPass(pass) => {
                        global_pass(pass, live_scripts)?
                    }
                    // A history copy is image-local source work: `produce` runs
                    // it once per production, whatever the number of outputs
                    // composed from it (decision `shared/history-localcopy-allowed`). The other typed built-ins
                    // consume owned image-local resources, group time/audio or
                    // the supported global tint slot only.
                    wlr_content::ImageEffect::CopyBackground
                    | wlr_content::ImageEffect::LocalCopy(_)
                    | wlr_content::ImageEffect::Godrays(_)
                    | wlr_content::ImageEffect::Tint(_)
                    | wlr_content::ImageEffect::AudioPulse(_)
                    | wlr_content::ImageEffect::WaterRipple(_) => {}
                }
            }
        }
        Ok(Self { scene })
    }
    pub(crate) fn scene(&mut self) -> &mut wlr_content::Scene {
        &mut self.scene
    }
}
fn global_pass(pass: &wlr_content::AuthoredPass, live_scripts: bool) -> Result<()> {
    ensure!(
        !pass.pipeline.closure.is_empty(),
        "shared authored pass has no prepared source closure"
    );
    // A script-driven material constant is written by the live SceneScript
    // runtime, once per production into the one shared renderer, so every
    // output shows the same value. Without that runtime it would freeze at its
    // authored value (decision `shared/live-scenescript-in-shared`).
    if !live_scripts && let Some(scripted) = pass.uniforms.iter().flat_map(|u| &u.scripted).next() {
        return Err(SharedContentRefusal(format!(
            "unsupported capability: constant_script {:?} in a Shared group needs live SceneScript (run the outputs as separate workers)",
            scripted.key
        ))
        .into());
    }
    for field in pass
        .pipeline
        .uniform_blocks
        .iter()
        .flat_map(|block| &block.fields)
    {
        let source_local = matches!(
            field.name.as_str(),
            "g_Time"
                | "g_ModelMatrix"
                | "g_ModelViewProjectionMatrix"
                | "g_ViewProjectionMatrix"
                | "g_EyePosition"
                | "g_Color"
                | "g_Color4"
                | "g_Alpha"
                | "g_Texture0Rotation"
                | "g_Texture0Translation"
        ) || field
            .name
            .strip_prefix("g_Texture")
            .and_then(|name| name.strip_suffix("Resolution"))
            .is_some_and(|slot| slot.parse::<u32>().is_ok_and(|slot| slot <= 7));
        shareable(field.value.is_some() || source_local, || {
            format!("unknown/output-local authored uniform {:?}", field.name)
        })?;
    }
    Ok(())
}

struct ControlledMember {
    expected: ExpectedMember,
    prepared: bool,
    allowed: bool,
    commit_policy: Arc<crate::manager::CommitPolicy>,
    delivered: bool,
    fenced: bool,
    detached: bool,
    reported: std::collections::VecDeque<FrameContext>,
    native_presented: Option<SentFrame>,
    confirmation_sent: Option<SentFrame>,
    /// Confirmed context for which the output already received a repaint request.
    confirmation_repaint: Option<FrameContext>,
    output_stop: wlr_platform::StopToken,
    cancel_unbound: bool,
    /// Presented-frame spacing last reported to the manager for this surface.
    interval: Option<Duration>,
    /// The furthest step reported since the last `Activate`.
    reached: Option<PresentStep>,
}

impl ControlledMember {
    fn set_allowed(&mut self, allowed: bool) {
        self.allowed = allowed;
        self.commit_policy.update(|state| {
            state.allowed = allowed && !self.detached && self.expected.withdrawal.is_none();
        });
    }
}

/// Outcome of trying to acknowledge an already presented frame after Confirm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresentConfirmation {
    Idle,
    Acknowledged,
    Repaint,
}

/// Arc operations under this lock never invoke a RawWaker vtable.
#[derive(Default)]
struct ControlWaker {
    current: Mutex<ControlWakerState>,
}
#[derive(Default)]
struct ControlWakerState {
    waker: Option<Arc<Waker>>,
    registration: u64,
    closed: bool,
}
#[derive(Clone, Copy)]
enum WakeSlot {
    Source,
    DesktopMute,
    Member(usize),
}
/// Keeps one waiter registered without retaining its Control or clearing replacements.
#[must_use = "keep the registration while the consumer can wait"]
pub(crate) struct WakeRegistration {
    control: std::sync::Weak<Control>,
    slot: WakeSlot,
    id: u64,
}
impl Drop for WakeRegistration {
    fn drop(&mut self) {
        let Some(control) = self.control.upgrade() else {
            return;
        };
        control.waker(self.slot).remove(self.id);
    }
}
impl ControlWaker {
    fn register(&self, waker: Waker) -> Result<u64> {
        let waker = Arc::new(waker);
        let (previous, initial, id) = {
            let mut state = self.current.lock().expect("control waker poisoned");
            let id = state
                .registration
                .checked_add(1)
                .context("control waker registration exhausted")?;
            // will_wake compares identity; unlike clone/drop/wake it invokes no vtable.
            let initial = !state
                .waker
                .as_ref()
                .is_some_and(|old| old.will_wake(&waker));
            state.registration = id;
            if state.closed {
                // Registration may race retirement. Recheck terminal state once,
                // without retaining a waiter after its owner has returned.
                (None, true, id)
            } else {
                (state.waker.replace(Arc::clone(&waker)), initial, id)
            }
        };
        drop(previous);
        if initial {
            waker.wake_by_ref();
        }
        Ok(id)
    }
    fn remove(&self, id: u64) {
        let removed = {
            let mut state = self.current.lock().expect("control waker poisoned");
            if state.registration == id {
                state.waker.take()
            } else {
                None
            }
        };
        drop(removed);
    }
    fn wake(&self) {
        let current = self
            .current
            .lock()
            .expect("control waker poisoned")
            .waker
            .clone();
        if let Some(current) = current {
            current.wake_by_ref();
        }
    }
    fn close(&self) -> bool {
        let (changed, current) = {
            let mut state = self.current.lock().expect("control waker poisoned");
            let changed = !state.closed;
            state.closed = true;
            (changed, state.waker.take())
        };
        if let Some(current) = current {
            current.wake_by_ref();
        }
        changed
    }
}

/// Declared before state guards, so even a failed DTO send notifies after unlock.
struct ControlNotification<'a> {
    control: &'a Control,
    members: u8,
    retired: u8,
    source: bool,
}
impl ControlNotification<'_> {
    fn member(&mut self, index: usize) {
        self.members |= 1 << index;
    }
    fn all(&mut self) {
        self.members = (1 << self.control.members.len()) - 1;
    }
    fn retire_member(&mut self, index: usize) {
        self.member(index);
        self.retired |= 1 << index;
    }
}
impl Drop for ControlNotification<'_> {
    fn drop(&mut self) {
        if self.members == 0 {
            return;
        }
        let mut changed = self.members & !self.retired != 0;
        for (index, waker) in self.control.member_wakers.iter().enumerate() {
            if self.retired & (1 << index) != 0 {
                changed |= waker.close();
            } else if self.members & (1 << index) != 0 {
                waker.wake();
            }
        }
        if changed && self.source {
            self.control.source_waker.wake();
        }
    }
}

/// Shared command mailboxes only; GPU/native resources remain their lane owners.
pub(crate) struct Control {
    group: GroupGeneration,
    root: Ticket,
    /// (revision, paused members, member caps).
    desktop_pause: Mutex<(u64, BTreeSet<String>, BTreeMap<String, u32>)>,
    source_waker: ControlWaker,
    desktop_mute_waker: ControlWaker,
    member_wakers: Vec<ControlWaker>,
    members: Vec<Mutex<ControlledMember>>,
    events: crate::manager::WorkerEvents,
    stop: wlr_platform::StopToken,
    source_clean: std::sync::atomic::AtomicBool,
    native_clean: std::sync::atomic::AtomicBool,
    native_finished: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    before_visual_publish: Mutex<Option<VisualPublicationPause>>,
}
#[cfg(test)]
struct VisualPublicationPause {
    paused: std::sync::mpsc::SyncSender<()>,
    resume: std::sync::mpsc::Receiver<()>,
}
impl Control {
    pub(crate) fn new(
        root: Ticket,
        members: Vec<(Assignment, Ticket)>,
        events: crate::manager::WorkerEvents,
        stop: wlr_platform::StopToken,
    ) -> Result<Arc<Self>> {
        ensure!(
            (1..=4).contains(&members.len()),
            "group bootstrap requires1..4 members"
        );
        let group = GroupGeneration::new(root.request)?;
        let member_wakers = (0..members.len())
            .map(|_| ControlWaker::default())
            .collect();
        let members = members
            .into_iter()
            .map(|(assignment, ticket)| {
                Mutex::new(ControlledMember {
                    expected: ExpectedMember {
                        address: MemberAddress {
                            group,
                            output: assignment.output.clone(),
                            ticket,
                        },
                        assignment,
                        current: None,
                        current_lane: None,
                        sent: None,
                        withdrawal: None,
                    },
                    prepared: false,
                    allowed: false,
                    commit_policy: Arc::default(),
                    delivered: false,
                    fenced: false,
                    detached: false,
                    reported: std::collections::VecDeque::new(),
                    native_presented: None,
                    confirmation_sent: None,
                    confirmation_repaint: None,
                    output_stop: wlr_platform::StopToken::default(),
                    cancel_unbound: false,
                    interval: None,
                    reached: None,
                })
            })
            .collect();
        Ok(Arc::new(Self {
            group,
            root,
            desktop_pause: Mutex::new((0, BTreeSet::new(), BTreeMap::new())),
            source_waker: ControlWaker::default(),
            desktop_mute_waker: ControlWaker::default(),
            member_wakers,
            members,
            events,
            stop,
            source_clean: std::sync::atomic::AtomicBool::new(false),
            native_clean: std::sync::atomic::AtomicBool::new(false),
            native_finished: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            before_visual_publish: Mutex::new(None),
        }))
    }
    fn waker(&self, slot: WakeSlot) -> &ControlWaker {
        match slot {
            WakeSlot::Source => &self.source_waker,
            WakeSlot::DesktopMute => &self.desktop_mute_waker,
            WakeSlot::Member(index) => &self.member_wakers[index],
        }
    }
    /// Installs the source waiter and wakes once to recheck edges before registration.
    /// A terminal slot wakes once without retaining the waiter; it does not resume.
    pub(crate) fn register_source_waker(
        self: &Arc<Self>,
        waker: Waker,
    ) -> Result<WakeRegistration> {
        let id = self.source_waker.register(waker)?;
        Ok(WakeRegistration {
            control: Arc::downgrade(self),
            slot: WakeSlot::Source,
            id,
        })
    }
    /// Installs the waiter for mute changes that only the shared source reads.
    pub(crate) fn register_desktop_mute_waker(
        self: &Arc<Self>,
        waker: Waker,
    ) -> Result<WakeRegistration> {
        let id = self.desktop_mute_waker.register(waker)?;
        Ok(WakeRegistration {
            control: Arc::downgrade(self),
            slot: WakeSlot::DesktopMute,
            id,
        })
    }

    pub(crate) fn wake_desktop_mute(&self) {
        self.desktop_mute_waker.wake();
    }

    /// Replacements are generation-safe; the caller holds this guard through its loop.
    pub(crate) fn register_member_waker(
        self: &Arc<Self>,
        index: usize,
        waker: Waker,
    ) -> Result<WakeRegistration> {
        let id = self
            .member_wakers
            .get(index)
            .context("unknown group member")?
            .register(waker)?;
        Ok(WakeRegistration {
            control: Arc::downgrade(self),
            slot: WakeSlot::Member(index),
            id,
        })
    }
    fn notification(&self) -> ControlNotification<'_> {
        ControlNotification {
            control: self,
            members: 0,
            retired: 0,
            source: true,
        }
    }
    pub(crate) fn set_desktop_pause(
        &self,
        revision: u64,
        values: &serde_json::Map<String, Value>,
    ) -> Result<()> {
        ensure!(
            values.len() == self.members.len(),
            "incomplete group desktop policy"
        );
        for member in &self.members {
            let member = member.lock().expect("member poisoned");
            ensure!(
                values
                    .get(&member.expected.address.output)
                    .is_some_and(|value| crate::manager::member_policy(value).is_ok()),
                "group desktop output mismatch"
            );
        }
        let mut desired = BTreeSet::new();
        let mut caps = BTreeMap::new();
        for (name, value) in values {
            match crate::manager::member_policy(value)? {
                (true, _) => {
                    desired.insert(name.clone());
                }
                (false, Some(cap)) => {
                    caps.insert(name.clone(), cap);
                }
                (false, None) => {}
            }
        }
        let mut notify = self.notification();
        // A member applies its pause in update; cap changes are local to its
        // platform. The source broadcasts only if its own pause state changes.
        notify.source = false;
        let mut current = self.desktop_pause.lock().expect("desktop policy poisoned");
        if revision < current.0 {
            return Ok(());
        }
        if revision == current.0 {
            ensure!(
                desired == current.1 && caps == current.2,
                "group desktop revision reused"
            );
            return Ok(());
        }
        for (index, member) in self.members.iter().enumerate() {
            let member = member.lock().expect("member poisoned");
            let output = &member.expected.address.output;
            if member.commit_policy.update(|state| {
                state.paused = desired.contains(output);
                state.cap = caps.get(output).copied();
            }) {
                notify.member(index);
            }
        }
        *current = (revision, desired, caps);
        Ok(())
    }
    /// The output member `index` shows on.
    pub(crate) fn member_output(&self, index: usize) -> String {
        self.members[index]
            .lock()
            .expect("member poisoned")
            .expected
            .address
            .output
            .clone()
    }
    pub(crate) fn commit_policy(&self, index: usize) -> Arc<crate::manager::CommitPolicy> {
        Arc::clone(
            &self.members[index]
                .lock()
                .expect("member poisoned")
                .commit_policy,
        )
    }
    pub(crate) fn member_desktop_paused(&self, index: usize) -> bool {
        let member = self.members[index].lock().expect("member poisoned");
        member.commit_policy.lock().paused
    }
    /// This member's own presentation cap; each output keeps its own limit.
    pub(crate) fn member_desktop_cap(&self, index: usize) -> Option<u32> {
        let member = self.members[index].lock().expect("member poisoned");
        member.commit_policy.lock().cap
    }
    pub(crate) fn source_desktop_paused(&self) -> bool {
        // Snapshot one atomic complete policy before examining live consumers.
        let paused = self
            .desktop_pause
            .lock()
            .expect("desktop policy poisoned")
            .1
            .clone();
        self.members.iter().all(|member| {
            let member = member.lock().expect("member poisoned");
            member.detached
                || member.fenced
                || member.output_stop.is_stopped()
                || !member.allowed
                || member.expected.current.is_none()
                || paused.contains(&member.expected.address.output)
        })
    }
    fn send(&self, message: Message) -> Result<()> {
        let value = serde_json::from_slice::<Value>(&message.encode()?)?;
        self.events.try_send(json!({"event":"shared-member","request":self.root.request,"connection":self.root.connection,"message":value})).context("group member event queue full/disconnected")
    }
    pub(crate) fn snapshot(&self, index: usize) -> Result<ExpectedMember> {
        Ok(self
            .members
            .get(index)
            .context("unknown group member")?
            .lock()
            .map_err(|_| anyhow::anyhow!("group member control poisoned"))?
            .expected
            .clone())
    }
    pub(crate) fn command(&self, message: Message) -> Result<()> {
        let mut notify = self.notification();
        if let Message::StopGroup(group) = message {
            ensure!(group == self.group, "stale group stop");
            if !self.stop.is_stopped() {
                self.stop.stop();
                notify.all();
            }
            return Ok(());
        }
        let Message::Member { address, event } = message else {
            unreachable!()
        };
        let (index, member) = self
            .members
            .iter()
            .enumerate()
            .find(|(_, member)| {
                member
                    .lock()
                    .is_ok_and(|member| member.expected.address == address)
            })
            .context("unknown group member address")?;
        let mut member = member
            .lock()
            .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
        ensure!(!member.detached, "member is already detached");
        if let MemberEvent::Confirm {
            sequence,
            confirmation,
        } = event
        {
            let current = member
                .expected
                .current
                .as_mut()
                .context("confirmation before visual binding")?;
            ensure!(
                sequence == current.sequence
                    && (confirmation == current.confirmation
                        || current.confirmation.checked_add(1) == Some(confirmation)),
                "stale member confirmation"
            );
            ensure!(
                member.prepared && member.allowed,
                "confirmation before member activation"
            );
            member
                .expected
                .current
                .as_mut()
                .expect("known context")
                .confirmation = confirmation;
            notify.member(index);
        }
        let expected = [member.expected.clone()];
        let matched = ExpectedGroup::new(self.group, &expected)?.validate(&Message::Member {
            address,
            event: event.clone(),
        })?;
        match matched {
            matched @ (Matched::Activate | Matched::Confirm) => {
                ensure!(member.prepared, "activation before member prepared");
                if matched == Matched::Activate {
                    member.reached = None;
                }
                member.set_allowed(true);
            }
            Matched::Detach => {
                member.set_allowed(false);
            }
            _ => bail!("manager sent a worker-event DTO as a command"),
        }
        notify.member(index);
        Ok(())
    }
    pub(crate) fn output_stop(&self, index: usize) -> wlr_platform::StopToken {
        self.members[index]
            .lock()
            .expect("group control poisoned")
            .output_stop
            .clone()
    }
    /// Decides under the same lock as visual binding. No fabricated binding or
    /// withdrawal receipt is needed for a member which cannot submit any buffer.
    pub(crate) fn stop_member(&self, output: &str, ticket: Ticket, nonce: u64) -> Result<()> {
        ensure!(nonce != 0, "zero member stop nonce");
        let mut notify = self.notification();
        let (index, lock) = self
            .members
            .iter()
            .enumerate()
            .find(|(_, member)| {
                member.lock().is_ok_and(|member| {
                    member.expected.address.output == output
                        && member.expected.address.ticket == ticket
                })
            })
            .context("stale member stop address")?;
        let mut member = lock
            .lock()
            .map_err(|_| anyhow::anyhow!("group control poisoned"))?;
        if member.detached || member.cancel_unbound || member.expected.withdrawal.is_some() {
            return Ok(());
        }
        member.set_allowed(false);
        notify.member(index);
        if let Some(current) = member.expected.current {
            let request = wlr_platform::VisualWithdrawalRequest {
                sequence: nonce,
                expected: current.binding,
            };
            member.expected.withdrawal = Some(request);
            // This precedes any receipt on the same authenticated event stream.
            self.events.try_send(json!({"event":"shared-member-stop-target","request":self.root.request,
                "output":output,"member_request":ticket.request,"member_connection":ticket.connection,
                "withdrawal":crate::manager_visual::request_value(request)})).context("member stop target queue unavailable")?;
        } else {
            member.cancel_unbound = true;
            let output_stop = member.output_stop.clone();
            drop(member);
            output_stop.stop();
        }
        Ok(())
    }
    pub(crate) fn output_returned(&self, index: usize, clean: bool) -> Result<()> {
        let mut notify = self.notification();
        let member = self.members[index]
            .lock()
            .map_err(|_| anyhow::anyhow!("group control poisoned"))?;
        // The native owner returned, regardless of its cleanup result. Closing
        // a notifier releases its waiter; it grants no clean-retirement proof.
        notify.retire_member(index);
        if member.cancel_unbound && clean {
            ensure!(
                member.expected.current.is_none()
                    && member.expected.withdrawal.is_none()
                    && !member.allowed,
                "unbound cancellation acquired a presentation context"
            );
            let address = &member.expected.address;
            self.events.try_send(json!({"event":"shared-member-unbound-cancelled","request":self.root.request,
                "output":address.output,"member_request":address.ticket.request,"member_connection":address.ticket.connection}))
                .context("unbound cancellation queue unavailable")?;
        }
        Ok(())
    }
    /// Reports a terminal participant failure after its native loop returned
    /// or when it could not start.
    pub(crate) fn member_failed(&self, index: usize, reason: &str) -> Result<()> {
        let mut notify = self.notification();
        {
            let mut member = self.members[index]
                .lock()
                .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
            member.set_allowed(false);
            notify.member(index);
            member.expected.current = None;
            member.expected.current_lane = None;
            member.interval = None;
            self.send(Message::Member {
                address: member.expected.address.clone(),
                event: MemberEvent::MemberFailed(crate::manager::wire_reason(reason)),
            })
        }
    }
    pub(crate) fn source_retired(&self, clean: bool) {
        self.source_clean
            .store(clean, std::sync::atomic::Ordering::Release);
        self.source_waker.close();
        self.desktop_mute_waker.close();
    }
    pub(crate) fn native_finished(&self, clean: bool) {
        self.native_clean
            .store(clean, std::sync::atomic::Ordering::Release);
        self.native_finished
            .store(true, std::sync::atomic::Ordering::Release);
        for waker in &self.member_wakers {
            waker.close();
        }
        self.source_waker.close();
        self.desktop_mute_waker.close();
    }
    pub(crate) fn cleanup_confirmed(&self) -> bool {
        self.native_finished
            .load(std::sync::atomic::Ordering::Acquire)
            && self.native_clean.load(std::sync::atomic::Ordering::Acquire)
            && self.source_clean.load(std::sync::atomic::Ordering::Acquire)
    }
    pub(crate) fn views(&self) -> Vec<crate::shared_host::BackgroundView> {
        self.members
            .iter()
            .map(|member| {
                let member = member.lock().expect("group member control poisoned");
                crate::shared_host::BackgroundView {
                    name: member.expected.address.output.clone(),
                    max_fps: member.expected.assignment.fps,
                    fps_mode: member.expected.assignment.fps_mode,
                }
            })
            .collect()
    }
    pub(crate) fn any_allowed(&self) -> bool {
        (0..self.members.len()).any(|index| self.allowed(index))
    }
    pub(crate) fn unbound(&self, index: usize) -> Result<()> {
        let mut notify = self.notification();
        {
            let mut member = self.members[index]
                .lock()
                .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
            member.expected.current = None;
            notify.member(index);
            member.expected.current_lane = None;
            member.set_allowed(false);
            member.prepared = false;
            // The manager forgets the spacing with the surface; the next one reports anew.
            member.interval = None;
            let address = &member.expected.address;
            self.events.try_send(json!({"event":"shared-member-unbound","request":self.root.request,"output":address.output,"member_request":address.ticket.request,"member_connection":address.ticket.connection})).context("group unbound event queue full/disconnected")
        }
    }
    /// Reports the presented-frame spacing this member's output applies now,
    /// once per change: a repeated value sends nothing and allocates nothing.
    pub(crate) fn frame_interval(&self, index: usize, interval: Duration) -> Result<()> {
        let mut member = self
            .members
            .get(index)
            .context("unknown group member")?
            .lock()
            .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
        if member.detached || member.interval == Some(interval) {
            return Ok(());
        }
        let interval_ns = u64::try_from(interval.as_nanos())
            .ok()
            .filter(|nanos| (1..=60_000_000_000).contains(nanos))
            .context("member frame interval must be 1 ns..60 s")?;
        self.send(Message::Member {
            address: member.expected.address.clone(),
            event: MemberEvent::FrameInterval { interval_ns },
        })?;
        member.interval = Some(interval);
        Ok(())
    }
    /// Reports the measured frame rate of this member's output; the
    /// platform already sends only moves beyond the threshold.
    pub(crate) fn frame_stats(&self, index: usize, stats: wlr_platform::FrameStats) -> Result<()> {
        let member = self
            .members
            .get(index)
            .context("unknown group member")?
            .lock()
            .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
        if member.detached {
            return Ok(());
        }
        self.send(Message::Member {
            address: member.expected.address.clone(),
            event: MemberEvent::FrameStats(stats),
        })
    }
    /// Reports a step of an activated member towards its confirmed frame, each once.
    pub(crate) fn reached(&self, index: usize, step: PresentStep) -> Result<()> {
        let mut member = self
            .members
            .get(index)
            .context("unknown group member")?
            .lock()
            .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
        if !member.allowed || member.detached || member.reached.is_some_and(|last| last >= step) {
            return Ok(());
        }
        self.send(Message::Member {
            address: member.expected.address.clone(),
            event: MemberEvent::Reached(step),
        })?;
        member.reached = Some(step);
        Ok(())
    }
    pub(crate) fn allowed(&self, index: usize) -> bool {
        self.members[index].lock().is_ok_and(|member| {
            member.allowed && !member.detached && member.expected.withdrawal.is_none()
        })
    }
    pub(crate) fn visual(&self, index: usize, binding: wlr_platform::VisualBinding) -> Result<()> {
        let mut notify = self.notification();
        {
            let mut member = self.members[index]
                .lock()
                .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
            ensure!(
                !member.detached && !member.cancel_unbound && member.expected.withdrawal.is_none(),
                "visual change after member withdrawal"
            );
            if member
                .expected
                .current
                .is_some_and(|current| current.binding == binding)
            {
                return Ok(());
            }
            let sequence = member
                .expected
                .current
                .map_or(Some(1), |current| current.sequence.checked_add(1))
                .context("member visual sequence exhausted")?;
            notify.member(index);
            member.expected.current = Some(FrameContext {
                binding,
                sequence,
                confirmation: 0,
            });
            member.expected.current_lane = None;
            member.prepared = false;
            member.set_allowed(false);
            #[cfg(test)]
            if let Some(VisualPublicationPause { paused, resume }) = self
                .before_visual_publish
                .lock()
                .expect("visual test hook poisoned")
                .take()
            {
                paused.send(()).context("visual test hook disconnected")?;
                resume.recv().context("visual test hook cancelled")?;
            }
            // stop_member must never publish its target before this binding.
            self.send(Message::Member {
                address: member.expected.address.clone(),
                event: MemberEvent::VisualState { binding, sequence },
            })
        }
    }
    pub(crate) fn prepared(&self, index: usize) -> Result<()> {
        let mut notify = self.notification();
        {
            let mut member = self.members[index]
                .lock()
                .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
            if member.prepared || member.detached {
                return Ok(());
            }
            let Some(current) = member.expected.current else {
                return Ok(());
            };
            let physical = current.binding.size.physical;
            let receipt = RenderReceipt {
                ticket: member.expected.address.ticket,
                width: physical.width,
                height: physical.height,
                rgba_bytes: physical.width as usize * physical.height as usize * 4,
            };
            member.prepared = true;
            notify.member(index);
            self.send(Message::Member {
                address: member.expected.address.clone(),
                event: MemberEvent::Prepared {
                    binding: current.binding,
                    sequence: current.sequence,
                    receipt,
                },
            })
        }
    }
    /// Captures the context of a frame that may still be cancelled.
    pub(crate) fn frame_context(&self, index: usize) -> Result<FrameContext> {
        let member = self.members[index]
            .lock()
            .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
        ensure!(
            member.allowed && member.expected.withdrawal.is_none(),
            "member cannot send a frame"
        );
        member
            .expected
            .current
            .context("frame before member visual binding")
    }

    /// The sink accepted this frame. Keep its original context across a
    /// confirmation edge, and preserve it as history across a rebind.
    pub(crate) fn record_submission(&self, index: usize, sent: SentFrame) -> Result<()> {
        let mut member = self.members[index]
            .lock()
            .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
        if member.expected.current.is_some_and(|current| {
            current.binding == sent.context.binding && current.sequence == sent.context.sequence
        }) {
            member.expected.current_lane = Some(sent.lane);
        }
        member.expected.sent = Some(sent);
        Ok(())
    }

    #[cfg(test)]
    fn submit_test_frame(&self, index: usize, lane: LaneSample) -> Result<()> {
        let context = self.frame_context(index)?;
        self.record_submission(index, SentFrame { context, lane })
    }
    pub(crate) fn present_message(&self, message: Message) -> Result<()> {
        let Message::Member {
            address,
            event: MemberEvent::FirstPresent(sent),
        } = &message
        else {
            bail!("native adapter did not return FirstPresent");
        };
        let sent = *sent;
        let member = self
            .members
            .iter()
            .find(|member| {
                member
                    .lock()
                    .is_ok_and(|member| member.expected.address == *address)
            })
            .context("native adapter member mapping changed")?;
        {
            let mut member = member
                .lock()
                .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
            // Control carries first-present gates, not a per-frame telemetry feed.
            if member.reported.contains(&sent.context) {
                return Ok(());
            }
            self.send(message)?;
            member.native_presented = Some(sent);
            member.reported.push_back(sent.context);
            while member.reported.len() > 4 {
                member.reported.pop_front();
            }
        }
        Ok(())
    }
    /// Called only by the source driver under this output's live Desired guard.
    /// The callback publishes source audio confirmation before the ACK can let
    /// the manager return permit-audio. It must not render or acquire resources.
    /// A superseded first present asks for one frame in the confirmed context.
    pub(crate) fn confirm_presented(
        &self,
        index: usize,
        identity: (u64, u64, u64),
        confirm_source: impl FnOnce(u64),
    ) -> Result<PresentConfirmation> {
        let mut member = self.members[index]
            .lock()
            .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
        let Some(sent) = member.native_presented else {
            return Ok(PresentConfirmation::Idle);
        };
        let Some(current) = member.expected.current else {
            return Ok(PresentConfirmation::Idle);
        };
        if self.stop.is_stopped()
            || member.detached
            || member.fenced
            || member.cancel_unbound
            || member.output_stop.is_stopped()
            || !member.prepared
            || !member.allowed
            || member.expected.withdrawal.is_some()
            || member.confirmation_sent == Some(sent)
            || sent.context.confirmation != 0
            || current
                != (FrameContext {
                    confirmation: 1,
                    ..sent.context
                })
        {
            return Ok(PresentConfirmation::Idle);
        }
        if member.expected.sent != Some(sent)
            || member.expected.current_lane != Some(sent.lane)
            || (sent.lane.lifetime, sent.lane.generation, sent.lane.demand) != identity
        {
            if member.confirmation_repaint == Some(current) {
                return Ok(PresentConfirmation::Idle);
            }
            member.confirmation_repaint = Some(current);
            return Ok(PresentConfirmation::Repaint);
        }
        let message = Message::Member {
            address: member.expected.address.clone(),
            event: MemberEvent::ConfirmedPresent {
                sent,
                confirmation: 1,
            },
        };
        ExpectedGroup::new(self.group, &[member.expected.clone()])?.validate(&message)?;
        confirm_source(1);
        self.send(message)?;
        member.confirmation_sent = Some(sent);
        Ok(PresentConfirmation::Acknowledged)
    }
    pub(crate) fn request_detach(
        &self,
        address: &MemberAddress,
        request: wlr_platform::VisualWithdrawalRequest,
    ) -> Result<()> {
        let mut notify = self.notification();
        let (index, member) = self
            .members
            .iter()
            .enumerate()
            .find(|(_, member)| {
                member
                    .lock()
                    .is_ok_and(|member| member.expected.address == *address)
            })
            .context("unknown detach member")?;
        let mut member = member
            .lock()
            .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
        ensure!(
            !member.detached
                && member
                    .expected
                    .current
                    .is_some_and(|current| current.binding == request.expected)
                && member.expected.withdrawal.is_none(),
            "stale/repeated member withdrawal"
        );
        member.expected.withdrawal = Some(request);
        member.set_allowed(false);
        notify.member(index);
        Ok(())
    }
    pub(crate) fn take_withdrawal(
        &self,
        index: usize,
    ) -> Option<wlr_platform::VisualWithdrawalRequest> {
        let mut member = self.members[index].lock().ok()?;
        if member.delivered {
            return None;
        }
        let request = member.expected.withdrawal?;
        member.delivered = true;
        Some(request)
    }
    pub(crate) fn fenced(
        &self,
        index: usize,
        request: wlr_platform::VisualWithdrawalRequest,
    ) -> Result<()> {
        let mut notify = self.notification();
        let mut member = self.members[index]
            .lock()
            .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
        ensure!(
            member.expected.withdrawal == Some(request) && member.delivered && !member.fenced,
            "stale member native fence"
        );
        member.fenced = true;
        notify.member(index);
        Ok(())
    }
    pub(crate) fn withdrawn(
        &self,
        index: usize,
        receipt: wlr_platform::VisualWithdrawalReceipt,
    ) -> Result<()> {
        let mut notify = self.notification();
        {
            let mut member = self.members[index]
                .lock()
                .map_err(|_| anyhow::anyhow!("group member control poisoned"))?;
            ensure!(
                member.fenced
                    && member.expected.withdrawal == Some(receipt.request)
                    && receipt.binding == receipt.request.expected,
                "stale actual member withdrawal"
            );
            member.detached = true;
            member.expected.withdrawal = None;
            notify.member(index);
            self.send(Message::Member {
                address: member.expected.address.clone(),
                event: MemberEvent::Detached(receipt),
            })
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemberStage {
    Waiting,
    Preparing,
    Prepared,
    Submitted,
    Confirming,
    Active,
    Detaching,
    Detached,
    CancelledUnbound,
    /// The participant returned after failure and released its native target.
    ReleasedAfterFailure,
    Failed,
}

const MEMBER_DETACH_TIMEOUT: &str =
    "Shared member visual retirement unconfirmed after the detach deadline";
/// How long a member gets to confirm its detach. A root whose members all
/// stop is stopped itself once they detached or this deadline passed.
const MEMBER_DETACH_GRACE: Duration = Duration::from_secs(5);
/// How long an activated member may take to confirm its first frame.
const ACTIVATION_GRACE: Duration = Duration::from_secs(10);
struct GroupMember {
    expected: ExpectedMember,
    stage: MemberStage,
    committed: bool,
    stop_requested: bool,
    stop_nonce: Option<u64>,
    historical_presents: u64,
    actual_confirmed: bool,
    visual_receipt: Option<wlr_platform::VisualWithdrawalReceipt>,
    contexts: std::collections::VecDeque<FrameContext>,
    deadline: Option<Instant>,
    /// The way to the confirmed frame since the last `Activate`.
    activation: Option<activation::Activation>,
    /// Presented-frame spacing the root reported last for this member's
    /// output (`frame-interval`); none while its surface is gone.
    applied_interval: Option<Duration>,
    /// Frame rate the root measured last on this member's output
    /// (`frame-stats`); none while its surface is gone.
    frame_stats: Option<wlr_platform::FrameStats>,
    /// The end of this member is in doubt: it kept its output past the detach
    /// deadline, or its root failed. Goes with the member's detach or with the
    /// proof that the root ended.
    doubt: Option<Doubt>,
}
impl GroupMember {
    /// Opens the presentation gate: the member has `ACTIVATION_GRACE` to confirm a frame.
    fn activate(&mut self, now: Instant) -> Result<Message> {
        let current = self
            .expected
            .current
            .context("prepared member without a binding")?;
        self.stage = MemberStage::Submitted;
        self.deadline = Some(now + ACTIVATION_GRACE);
        self.activation = Some(activation::Activation::new(now));
        Ok(Message::Member {
            address: self.expected.address.clone(),
            event: MemberEvent::Activate {
                sequence: current.sequence,
                confirmation: current.confirmation,
            },
        })
    }

    /// Past the presentation gate, waiting to be committed.
    fn first_frame_confirmed(&self) -> bool {
        self.stage == MemberStage::Confirming && self.actual_confirmed
    }

    /// Why the presentation gate ran out.
    fn stuck(&self, now: Instant, page: &wlr_control::protocol::PageStatus) -> String {
        let step = self.activation.as_ref().map_or_else(
            || "not activated".to_owned(),
            |activation| activation.stuck(now),
        );
        // Its picture went with the browser, whatever the member reached before.
        if page.restarting {
            format!("the browser of the page is being started again; {step}")
        } else {
            step
        }
    }

    fn fits_assignment(&self, desired: &Assignment) -> bool {
        let launched = &self.expected.assignment;
        transitions::fit(launched, launched, desired) != transitions::Fit::Relaunch
    }

    /// The detach deadline elapsed; the member still holds its output.
    fn detach_overdue(&self) -> bool {
        self.stage == MemberStage::Detaching && self.doubt.is_some()
    }

    fn confirmed_existing_native_frame(&self) -> bool {
        !self.stop_requested
            && self.actual_confirmed
            && matches!(self.stage, MemberStage::Confirming | MemberStage::Active)
            && self.expected.withdrawal.is_none()
            && self.expected.sent.is_some_and(|sent| {
                sent.context.confirmation == 0
                    && self.expected.current_lane == Some(sent.lane)
                    && self.expected.current
                        == Some(FrameContext {
                            confirmation: 1,
                            ..sent.context
                        })
            })
    }
}

/// Observations used to attribute this generation's outcome to its outputs.
/// None of these retained values grants retirement authority.
#[derive(Default)]
struct TerminalObservations {
    /// Assignments taken live, by member output. Without a live update the
    /// effective assignment is the launch assignment.
    effective_assignments: BTreeMap<String, Assignment>,
    scope: Option<Value>,
    audio: Option<Value>,
    /// Source startup was announced, or the event stream lost observations.
    source_receipt_required: bool,
    /// A promoted candidate can still lose its sound before its audio permit.
    candidate_promoted: bool,
    /// The sound failed and was detached while the root kept running
    /// (decision `groups/sound-failure-keeps-picture`): its actor joined with an operational fault that is
    /// not a cleanup failure of this generation.
    audio_detached: bool,
    /// The root retired refusing its prepared content as unfit for a Shared
    /// process ([`SHARED_CONTENT_REFUSAL`]), with its diagnostic: the
    /// failure separates the outputs instead of failing them (decision
    /// `shared/auto-topology`, transition 7).
    refused: Option<String>,
    /// The manager used this generation's refusal to split the plan. Its
    /// remaining scope retirement is only a barrier for the separate launches.
    separated_after_refusal: bool,
}
pub(super) struct TerminalRecord {
    generation: u64,
    value: Value,
}
#[derive(Clone, Copy)]
enum Completion {
    CleanRetirement,
    ScopeExtinction,
}
impl Completion {
    fn name(self) -> &'static str {
        match self {
            Self::CleanRetirement => "clean-retirement",
            Self::ScopeExtinction => "scope-extinction",
        }
    }
}
/// Machine-readable start of the status warning of a Shared group that runs
/// without sound after its sound kept failing (decision `groups/exhausted-sound-failures-start-silent`).
pub(super) const AUDIO_DISABLED_CODE: &str = "audio-disabled-after-failures";

/// Sound health of a Shared group within its restart episode (decision `groups/exhausted-sound-failures-start-silent`).
/// Lives until the next explicit user action on the group, not in the Store:
/// a manager restart starts the group with sound.
#[derive(Debug, Default)]
pub(super) struct GroupAudioHealth {
    /// Failures of this episode caused by the group's sound, and the last one.
    audio_failures: u32,
    last_audio: Option<String>,
    /// A failure that was not the sound's: the limit is not lifted.
    other_failure: bool,
    /// The group runs without sound: failures and last reason that led there.
    /// Set once per episode; a later exhaustion does not mute again.
    silenced: Option<(u32, String)>,
    /// Since when the running generation plays without sound because its
    /// sound failed in place (decision `groups/sound-failure-keeps-picture`); `None` for a launch without
    /// sound (decision `groups/exhausted-sound-failures-start-silent`).
    detached_at: Option<Instant>,
}
pub(super) struct GroupWorker {
    specification: GroupSpecification,
    owner: Assignment,
    pub(super) worker: Worker,
    members: Vec<GroupMember>,
    profile: bool,
    clock: Option<crate::managed_audio::ipc::Writer>,
    endpoint: String,
    pub(super) audio_started: bool,
    audio_permitted: bool,
    source_clean: Option<bool>,
    stopping: bool,
    /// SIGTERM has been requested and the root still needs its IPC stop attempt.
    stop_command_pending: bool,
    /// Cleanup deadline shared by launches waiting on this retiring root.
    successor_deadline: Option<Instant>,
    error: Option<wlr_control::protocol::Problem>,
    /// The root failed by itself, not during a requested stop; the bounded
    /// automatic restart owns the outcome (decision `groups/shared-process-failure-group-error`).
    crashed: bool,
    dirty: bool,
    terminal: TerminalObservations,
    /// `Some` while this generation is a make-before-break candidate next to
    /// the running generation of its group (`Server::group_candidates`);
    /// `None` for an ordinary generation (decision `shared/group-make-before-break`).
    candidate_phase: Option<CandidatePhase>,
    /// Request of the running generation a candidate replaces; `None` for an
    /// ordinary generation.
    replaces: Option<u64>,
    /// Memory watch of a candidate until `RetiringOld` (decision
    /// `shared/group-candidate-fit`): it lives and goes with the candidate,
    /// so nothing is read in the steady state.
    fit: Option<super::group_fit::FitMonitor>,
}
impl GroupWorker {
    /// An assignment of the group's one wallpaper: every member shows it.
    pub(super) fn wallpaper_member(&self) -> Option<&Assignment> {
        self.specification.members.first()
    }
    pub(super) fn holds_audible_playback(&self) -> bool {
        self.source_clean != Some(true) && self.worker.holds_audible_playback()
    }

    fn effective_assignment<'a>(&'a self, member: &'a GroupMember) -> &'a Assignment {
        self.terminal
            .effective_assignments
            .get(&member.expected.address.output)
            .unwrap_or(&member.expected.assignment)
    }

    /// Each member that has not been asked to detach: its output and its
    /// effective assignment. Includes members that can fail before showing.
    pub(super) fn shown_members(&self) -> impl Iterator<Item = (&str, &Assignment)> {
        self.members
            .iter()
            .filter(|member| !member.stop_requested)
            .map(move |member| {
                (
                    member.expected.address.output.as_str(),
                    self.effective_assignment(member),
                )
            })
    }

    /// The launch assignments used to simulate the first-frame events.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn launched_members(&self) -> impl Iterator<Item = (&str, &Assignment)> {
        self.members
            .iter()
            .filter(|member| !member.stop_requested)
            .map(|member| {
                (
                    member.expected.address.output.as_str(),
                    &member.expected.assignment,
                )
            })
    }

    /// This generation's member has shown this assignment on its output.
    pub(super) fn member_shows(&self, assignment: &Assignment) -> bool {
        !self.stopping
            && !self.crashed
            && self.members.iter().any(|member| {
                member.stage == MemberStage::Active
                    && !member.stop_requested
                    && self.effective_assignment(member) == assignment
            })
    }

    /// Internal group id of this generation's Shared process.
    pub(super) fn process_id(&self) -> &str {
        &self.specification.id
    }

    /// Each member's output and the logical size of its bound surface.
    pub(super) fn member_logical_sizes(&self) -> impl Iterator<Item = (&str, Option<[u32; 2]>)> {
        self.members.iter().map(|member| {
            (
                member.expected.address.output.as_str(),
                member
                    .expected
                    .current
                    .map(|current| current.binding.size.css_size),
            )
        })
    }

    pub(super) fn desktop_targets(
        &self,
        policy: &super::desktop_policy::Policy,
        desired: &BTreeMap<String, Assignment>,
    ) -> Option<(Value, bool)> {
        if self.stopping || self.error.is_some() {
            return None;
        }
        // Absent/unbound members cannot keep audio running. Each member is
        // decided under its own assignment's policies.
        Some(super::desktop_policy::group_targets(
            self.members.iter().map(|member| {
                let output = member.expected.address.output.as_str();
                let live = !member.stop_requested
                    && member.expected.current.is_some()
                    && matches!(member.stage, MemberStage::Active | MemberStage::Confirming);
                let power = desired
                    .get(output)
                    .map(|assignment| assignment.power)
                    .unwrap_or_default();
                let mut decision = policy.decide(output, &power);
                // A lower `cap` fps saved while the group runs is a
                // presentation cap of this member (decision `groups/fps-lowering-member-display-limit`).
                let launched = &member.expected.assignment;
                if let Some(next) = desired.get(output)
                    && launched.fps_mode == wlr_platform::FpsMode::Cap
                    && next.fps_mode == wlr_platform::FpsMode::Cap
                    && next.fps < launched.fps
                {
                    decision.limit_fps(next.fps);
                }
                (output, live, member.stage == MemberStage::Active, decision)
            }),
        ))
    }

    /// The root still takes desktop policy: its channel is open and the
    /// generation is not going away. Once every member was asked to detach,
    /// the root retires itself and may hang up at any moment (decision `groups/stop-self-removed-root-not-failure`);
    /// the next generation gets the policy afresh under its own ticket
    /// (decision `groups/no-desktop-policy-to-exiting-root`).
    pub(super) fn takes_desktop_policy(&self) -> bool {
        !self.stopping
            && !self.crashed
            && !self.worker.closed
            && self.worker.exit.is_none()
            && !self.members.iter().all(|member| member.stop_requested)
    }
    fn send_command(&mut self, value: &Value) -> Result<()> {
        let result = super::send(&mut self.worker.stream, value);
        // write_bounded leaves the descriptor mode alone; the restore keeps
        // Worker::events' nonblocking reads guaranteed whatever ran before.
        let restored = self
            .worker
            .stream
            .set_nonblocking(true)
            .context("restoring group worker poll mode");
        crate::web::finish(result, restored)
    }
    fn send(&mut self, message: Message) -> Result<()> {
        let message = serde_json::from_slice::<Value>(&message.encode()?)?;
        self.send_command(&json!({"command":"shared-member","message":message}))
    }
    fn stop(&mut self) -> Result<()> {
        let signal = self.request_stop();
        self.finish_stop_until(signal, Instant::now() + Duration::from_secs(5))
    }
    fn request_stop(&mut self) -> Result<()> {
        // poll_groups alone drains this stream: generic stop_worker would consume
        // and discard member/source receipts before the group can record them.
        self.stopping = true;
        self.stop_command_pending = true;
        self.dirty = true;
        self.worker.stage = Stage::Retiring;
        // Enforced only for a root outside its generation's scope (decision
        // `manager/root-stop-bound-outside-scope`).
        self.worker
            .arm_stop_bound(Instant::now() + super::WORKER_STOP_GRACE);
        let signal = self.worker.owned.request_stop();
        self.worker.stop_error = signal.as_ref().err().map(bounded);
        signal
    }
    fn finish_stop_until(&mut self, signal: Result<()>, deadline: Instant) -> Result<()> {
        if !std::mem::take(&mut self.stop_command_pending) || self.crashed {
            return signal;
        }
        // The root retires itself once its last member detached and may have
        // closed its control channel before this stop (decision `groups/stop-self-removed-root-not-failure`): a root
        // that hung up needs no command, and EPIPE/ECONNRESET from one is
        // that retirement, not a failure. Its proof is still required:
        // receipts on close (`advance_group`) and a successful exit.
        let command = if self.worker.closed || self.worker.exit.is_some() {
            Ok(())
        } else {
            #[cfg(all(test, target_os = "linux"))]
            runtime_tests::observe_root_stop_write(&self.worker);
            self.worker.stop_command_until(deadline)
        };
        let result = crate::web::finish(signal, command);
        if let Err(error) = &result {
            self.worker.stop_error = Some(bounded(error));
        }
        result
    }
    fn stop_member(&mut self, index: usize, nonce: u64) -> Result<()> {
        let member = &mut self.members[index];
        if member_detached(member) || member.stage == MemberStage::Detaching {
            return Ok(());
        }
        self.dirty = true;
        member.stop_requested = true;
        member.stop_nonce = Some(nonce);
        member.stage = MemberStage::Detaching;
        member.deadline = Some(Instant::now() + MEMBER_DETACH_GRACE);
        let address = &member.expected.address;
        let message = json!({"command":"shared-stop-member","output":address.output,
            "member_request":address.ticket.request,"member_connection":address.ticket.connection,"nonce":nonce});
        let event = format!("member-stop-sent:{}", address.output);
        let sent = self.send_command(&message);
        // Rebuild timeline for the journal: stop sent, member receipts, root
        // receipts and exit (decision `groups/rebuild-trace-in-log`).
        self.worker.trace_handoff(&event);
        sent
    }
    /// The source of this root is gone. Every kind sends
    /// `shared-profile-prepared` before it runs the source: only a root with no
    /// evidence of startup and a clean worker receipt had none to retire.
    fn source_confirmed(&self) -> bool {
        self.source_clean == Some(true)
            || (self.source_clean.is_none()
                && !self.terminal.source_receipt_required
                && !self.profile
                && !self.audio_started
                && !self.audio_permitted
                && self.worker.clean == Some(true))
    }
    pub(super) fn candidate_took_over(&self) -> bool {
        matches!(
            self.candidate_phase,
            Some(CandidatePhase::RetiringOld | CandidatePhase::Confirming)
        )
    }
    fn took_over(&self) -> bool {
        self.terminal.candidate_promoted || self.candidate_took_over()
    }
    fn ensure_candidate_abortable(&self, reason: &str) -> Result<()> {
        ensure!(
            !self.candidate_took_over(),
            "cannot abort group {} candidate after it took over: {reason}",
            self.specification.id
        );
        Ok(())
    }
    fn status(&self, audio: Option<&controller_audio::Slot>) -> Value {
        let members:Vec<_>=self.members.iter().map(|member|json!({"output":member.expected.address.output,"ticket":{"request":member.expected.address.ticket.request,"connection":member.expected.address.ticket.connection},"stage":format!("{:?}",member.stage),"current_binding":member.expected.current.map(|current|crate::manager_visual::binding_value(current.binding)),"historical_native_gate_receipts":member.historical_presents,"confirmed_existing_native_frame":!self.stopping && member.confirmed_existing_native_frame(),"target_presence":"native-lifetime-only; not compositor-output or scanout proof","visual_withdrawal_receipt":member.visual_receipt.map(crate::manager_visual::receipt_value),"enabled":!member.stop_requested,"detached_visual_only":member.stage==MemberStage::Detached})).collect();
        json!({"id":self.specification.id,"generation":self.worker.ticket.request,"pid":self.worker.owned.id(),"members":members,"prepared_source_profile":self.profile,"source_retired_clean":self.source_clean,"process_exit":self.worker.exit.map(WorkerExit::observed).map(WorkerExit::value),"clean_ack":self.worker.clean,"script_generation":self.worker.script_generation,"script_restarting":self.worker.script_restarting,"degraded":self.worker.degraded,"audio":audio.map(controller_audio::Slot::status),"error":self.error.as_ref().and_then(|problem| problem.message.as_deref()),"native_present_is_not_scanout":true})
    }
}

/// The write failed because the peer closed its end of the control channel.
pub(super) fn peer_gone(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|cause| {
            matches!(
                cause.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            )
        })
}

/// Longest preparation of a make-before-break candidate generation: from its
/// launch until every member is `Prepared`. Past it the candidate is refused
/// (`activation-timeout`) and the running generation stays untouched
/// (decision `shared/group-make-before-break`). A worker gets 30 s per configure sequence (`advance`); a
/// group adds the root's source preparation and its members' binding, hence
/// 45 s. `accepted` is answered before preparation, so no client reply wait
/// (`result_wait`, 10 s) depends on it.
pub(crate) const CANDIDATE_PREPARE_DEADLINE: Duration = Duration::from_secs(45);

/// How a running group takes a new generation (decisions `manager/rollback-before-first-frame`, `shared/group-make-before-break`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GroupSwitch {
    /// The usual path: the new generation prepares next to the running one,
    /// which retires only after the new members' first frames.
    MakeBeforeBreak,
    /// The fallback when two generations do not fit (memory, GPU): the
    /// running generation retires first and the new one launches after it;
    /// a failure before the first frame relaunches the previous assignment
    /// (decision `manager/rollback-before-first-frame`).
    BreakBeforeMake,
}

/// Whether a candidate generation fits next to the running one (decision `shared/group-make-before-break`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CandidateFit {
    /// Both generations fit the memory and GPU budgets.
    Fits,
    /// They do not; the switch falls back to break-before-make before any
    /// preparation.
    Exceeds { reason: String },
}

/// Lifecycle of a make-before-break candidate generation (decision `shared/group-make-before-break`),
/// after the independent output's candidate (`Stage`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CandidatePhase {
    /// The root prepares its source and members; nothing is shown. Past
    /// `deadline` ([`CANDIDATE_PREPARE_DEADLINE`]) the candidate is refused.
    Preparing { deadline: Instant },
    /// Every member is `Prepared`; `Activate` is held by the manager.
    Prepared,
    /// `Activate` sent; waiting for every member's first present.
    Activating,
    /// Every member presented; the running generation's members are being
    /// stopped. Irreversible: a failure from here on is a group failure.
    RetiringOld,
    /// The running generation is gone; confirmation, commit and the sound
    /// handoff.
    Confirming,
}

impl Server {
    /// Whether a candidate generation of group `id` fits next to its running
    /// generation: the weight of a generation against `MemAvailable` (and free
    /// VRAM on a discrete card) with a reserve, and memory pressure (`manager_group_fit.rs`,
    /// decision `shared/group-candidate-fit`).
    pub(crate) fn candidate_fits(&self, id: &str) -> CandidateFit {
        use super::group_fit::{Candidate, ProjectShape, assess, loose_textures};
        use wlr_content::ProjectKind;
        let Some(running) = self.groups.get(id) else {
            return self.merge_fits(id);
        };
        let next = self.shared_desired.as_ref().and_then(|shared| {
            shared
                .specifications()
                .into_iter()
                .find(|specification| specification.id == id)
        });
        let first = next.as_ref().and_then(|next| next.members.first());
        let candidate = match first {
            Some(first) if first.project == running.owner.project => Candidate::SameProject,
            Some(first) => {
                // Members keep their outputs; their surfaces are the running
                // generation's. A member without one, a video frame extent or
                // a packaged Scene is not read here: those fall back to the fact.
                let surfaces = next.as_ref().and_then(|next| {
                    next.members
                        .iter()
                        .map(|member| {
                            running
                                .members
                                .iter()
                                .find(|running| running.expected.address.output == member.output)
                                .and_then(|running| running.expected.current)
                                .map(|current| current.binding.size)
                        })
                        .collect::<Option<Vec<_>>>()
                });
                let shape = surfaces.and_then(|surfaces| {
                    let resolved =
                        crate::project_selection::resolve(&first.project, &first.dependencies)
                            .ok()?;
                    match resolved.project().kind() {
                        ProjectKind::Scene => {
                            // Its own script worker runs next to the running
                            // one's; an unreadable plan is left to loading, as
                            // in admission.
                            let scripts = wlr_content::SceneScriptPlan::read(
                                &resolved,
                                first.assets.as_deref(),
                            )
                            .is_ok_and(|plan| plan.is_some());
                            let textures = loose_textures(resolved.base_root())?;
                            Some(ProjectShape::scene(&surfaces, textures, scripts))
                        }
                        ProjectKind::Web => Some(ProjectShape::web(&surfaces)),
                        ProjectKind::Video => None,
                        _ => None,
                    }
                });
                Candidate::Other(shape)
            }
            None => Candidate::Other(None),
        };
        assess(
            &self.memory_roots,
            Some(running.worker.owned.id()),
            &candidate,
            self.recovery.unshown_memory(),
        )
    }

    /// Whether a new Shared process `id` fits next to the processes its
    /// outputs show (transition 1 of decision `shared/auto-topology`). The
    /// outputs show its own recipe, so the weight of one of them (an
    /// independent worker, or another group's root) is the estimate; with
    /// nothing readable it is the safe floor of `assess`.
    fn merge_fits(&self, id: &str) -> CandidateFit {
        use super::group_fit::{Candidate, assess};
        let members: Vec<Assignment> = self
            .shared_desired
            .as_ref()
            .and_then(|shared| {
                shared
                    .specifications()
                    .into_iter()
                    .find(|specification| specification.id == id)
            })
            .map(|specification| specification.members)
            .unwrap_or_default();
        let Some(first) = members.first() else {
            return CandidateFit::Fits;
        };
        let shown = members.iter().find_map(|member| {
            if let Some(worker) = self
                .active
                .get(&member.output)
                .filter(|worker| worker.stage == Stage::Active)
            {
                let project = self
                    .state
                    .outputs
                    .get(&member.output)
                    .and_then(|output| output.confirmed.as_ref())
                    .map(|assignment| assignment.project.clone());
                return Some((worker.owned.id(), project));
            }
            self.groups.values().find_map(|group| {
                group
                    .members
                    .iter()
                    .any(|other| {
                        other.expected.address.output == member.output && !other.stop_requested
                    })
                    .then(|| (group.worker.owned.id(), Some(group.owner.project.clone())))
            })
        });
        let (root, candidate) = match shown {
            Some((root, Some(project))) if project == first.project => {
                (Some(root), Candidate::SameProject)
            }
            Some((root, _)) => (Some(root), Candidate::Other(None)),
            None => (None, Candidate::Other(None)),
        };
        assess(
            &self.memory_roots,
            root,
            &candidate,
            self.recovery.unshown_memory(),
        )
    }

    /// Starts a candidate generation of desired group `id` next to its
    /// running one (decision `shared/group-make-before-break`). `Ok(true)`:
    /// the candidate prepares; `Ok(false)`: none started (no healthy running
    /// generation, a candidate already lives, quiesce, or launch admission
    /// failed), and the caller falls back to break-before-make. A root that
    /// failed its handshake ends the transaction through the owed launch.
    pub(crate) fn start_group_candidate(&mut self, id: &str) -> Result<bool> {
        if self.quiesce.is_some() || self.group_candidates.contains_key(id) {
            return Ok(false);
        }
        // Next to its running generation, or, for a new Shared process,
        // next to the processes its outputs show (transition 1 of decision
        // `shared/auto-topology`).
        let replaces = match self.groups.get(id) {
            Some(running) => {
                if running.stopping || running.crashed || running.error.is_some() {
                    return Ok(false);
                }
                Some(running.worker.ticket.request)
            }
            None => None,
        };
        let Some(specification) = self.shared_desired.as_ref().and_then(|shared| {
            shared
                .specifications()
                .into_iter()
                .find(|specification| specification.id == id)
        }) else {
            return Ok(false);
        };
        let enabled: BTreeSet<String> = specification
            .members
            .iter()
            .map(|member| member.output.clone())
            .filter(|name| self.enabled.contains(name))
            .collect();
        if enabled.is_empty() {
            return Ok(false);
        }
        let specification = if enabled.len() < specification.members.len() {
            project_enabled_specification(specification, &enabled)?
        } else {
            specification
        };
        if replaces.is_none() {
            // A new process's own scope, sound and capability must be free,
            // as for its ordinary launch (`group_launch_ready`).
            let key = format!("@shared:{id}");
            if self.audio.contains_key(&key)
                || self.recovery.has_output(&key)
                || self.recovery.require_group_capability().is_err()
            {
                return Ok(false);
            }
        }
        self.admit_launch(&enabled.into_iter().collect::<Vec<_>>())?;
        match self.launch_generation(specification, replaces, true) {
            Ok(candidate) => {
                match replaces {
                    Some(replaces) => eprintln!(
                        "manager shared group {id}: candidate generation {} prepares next to {replaces}",
                        candidate.worker.ticket.request
                    ),
                    None => eprintln!(
                        "manager shared group {id}: candidate generation {} prepares next to the processes its outputs show",
                        candidate.worker.ticket.request
                    ),
                }
                self.group_candidates.insert(id.to_owned(), candidate);
                Ok(true)
            }
            Err(error) if error.is::<WorkerHandshakeFailure>() => Err(error),
            Err(error) => {
                eprintln!(
                    "manager shared group {id}: no make-before-break candidate, falling back to break-before-make: {error:#}"
                );
                Ok(false)
            }
        }
    }

    /// One poll of a candidate generation: its events, phase, deadline,
    /// activation and the retirement of the running generation it replaces.
    /// An error before `RetiringOld` is the candidate's refusal (the caller
    /// aborts it); from `RetiringOld` on it is a failure of the group.
    pub(crate) fn advance_group_candidate(&mut self, candidate: &mut GroupWorker) -> Result<()> {
        self.group_events(candidate)?;
        ensure!(
            !candidate.worker.compositor_lost,
            "{}",
            candidate
                .worker
                .retirement_diagnostic("Wayland compositor lost")
        );
        if !candidate.stopping && candidate.members.iter().any(|member| member.stop_requested) {
            self.advance_group_retirement(candidate)?;
        }
        if candidate.stopping {
            if candidate.worker.closed || candidate.worker.exit.is_some() {
                ensure!(
                    candidate.worker.clean == Some(true) && candidate.source_confirmed(),
                    "candidate process closed without actual source/cleanup receipts"
                );
            }
            return Ok(());
        }
        ensure!(
            !candidate.worker.closed && candidate.worker.exit.is_none(),
            "{}",
            root_end(
                &candidate.worker,
                "candidate root exited before its generation was committed"
            )
        );
        if self.quiesce.is_some() || candidate.members.iter().all(|member| member.stop_requested) {
            return Ok(());
        }
        let now = Instant::now();
        if matches!(
            candidate.candidate_phase,
            Some(
                CandidatePhase::Preparing { .. }
                    | CandidatePhase::Prepared
                    | CandidatePhase::Activating
            )
        ) {
            self.candidate_still_possible(candidate, now)?;
        }
        if let Some(CandidatePhase::Preparing { deadline }) = candidate.candidate_phase {
            // Only members whose output is connected are waited for; a
            // member without one waits for it as in the running generation
            // (decision `shared/group-candidate-absent-output`).
            let present: Vec<bool> = candidate
                .members
                .iter()
                .map(|member| {
                    !member.stop_requested
                        && self.group_output_present(
                            &candidate.specification.id,
                            &member.expected.address.output,
                        )
                })
                .collect();
            if now >= deadline {
                bail!(CandidateTimeout {
                    unprepared: candidate
                        .members
                        .iter()
                        .zip(&present)
                        .filter(|(member, present)| {
                            **present && member.stage != MemberStage::Prepared
                        })
                        .map(|(member, _)| member.expected.address.output.clone())
                        .collect(),
                });
            }
            let prepared = candidate.profile
                && present.contains(&true)
                && candidate
                    .members
                    .iter()
                    .zip(&present)
                    .filter(|(_, present)| **present)
                    .all(|(member, _)| member.stage == MemberStage::Prepared);
            if prepared {
                candidate.candidate_phase = Some(CandidatePhase::Prepared);
            }
        }
        if candidate.candidate_phase == Some(CandidatePhase::Prepared) {
            // Activate is held until every member with an output is
            // Prepared, then goes to all of them at once.
            candidate.dirty = true;
            candidate.candidate_phase = Some(CandidatePhase::Activating);
        }
        if matches!(
            candidate.candidate_phase,
            Some(
                CandidatePhase::Activating
                    | CandidatePhase::RetiringOld
                    | CandidatePhase::Confirming
            )
        ) {
            // The members held at `Prepared`, and from then on a member
            // whose output came back and prepared late: it shows as soon as
            // it is ready, as in a running generation.
            activate_prepared_members(candidate, now)?;
        }
        if candidate.candidate_phase == Some(CandidatePhase::Activating) {
            // The gate of an activated member; a member that binds after
            // `Activate` is not waited for here.
            let activated = || {
                candidate.members.iter().filter(|member| {
                    !member.stop_requested
                        && matches!(
                            member.stage,
                            MemberStage::Submitted | MemberStage::Confirming
                        )
                })
            };
            // Every member got its deadline with the same `Activate`: only one
            // still without its frame is to blame.
            if let Some(member) = activated().find(|member| {
                !member.first_frame_confirmed()
                    && member.deadline.is_some_and(|deadline| now >= deadline)
            }) {
                bail!(
                    "candidate member {} presentation gate timed out: {}",
                    member.expected.address.output,
                    member.stuck(now, &candidate.worker.page)
                );
            }
            // Every activated member presented and confirmed its first
            // frame; a member that lost its output meanwhile waits for it.
            let presented =
                activated().next().is_some() && activated().all(GroupMember::first_frame_confirmed);
            if presented {
                // The group's sound moves to the candidate first: a cut
                // without overlap once its prepared source is ready, or the
                // old sound ends with its generation (decision
                // `audio/group-generation-handoff`).
                // A merge candidate (no running generation of its own) has
                // no group sound to take over: the outputs' previous sound
                // ends with their processes and the candidate starts its own
                // once that is gone (`Confirming`); its scope is its own
                // from the start (transition 1 of decision
                // `shared/auto-topology`).
                if let Some(from) = candidate.replaces {
                    self.handoff_group_audio(
                        &candidate.owner.output,
                        from,
                        candidate.worker.ticket.request,
                    )?;
                    // The candidate takes the group's scope over: a fresh restart
                    // episode, the running generation superseded (decision
                    // `shared/group-candidate-generation-scope`).
                    self.recovery
                        .take_over_group(candidate.worker.ticket.request)?;
                }
                // Irreversible from here: the running members withdraw.
                candidate.dirty = true;
                candidate.candidate_phase = Some(CandidatePhase::RetiringOld);
                candidate.fit = None;
                for member in candidate
                    .members
                    .iter_mut()
                    .filter(|member| !member.stop_requested)
                {
                    member.deadline = None;
                }
                self.retire_replaced(candidate)?;
            }
        }
        if candidate.candidate_phase == Some(CandidatePhase::RetiringOld) {
            if self.replaced_alive(candidate) {
                for name in self.generation_outputs(candidate) {
                    self.defer_transaction_cleanup(&name);
                }
            } else {
                candidate.dirty = true;
                candidate.candidate_phase = Some(CandidatePhase::Confirming);
            }
        }
        if candidate.candidate_phase == Some(CandidatePhase::Confirming)
            && candidate.clock.is_some()
            && !candidate.audio_started
            && !self.audio.contains_key(&candidate.owner.output)
        {
            // No sound to hand over (the running generation was silent, or
            // its sound was not live when the candidate prepared): the
            // candidate starts its own once the old sound is gone, and its
            // first committed frames start it, as a fresh generation's.
            let clock = candidate.clock.take();
            self.prepare_group_audio(
                &candidate.owner,
                &candidate.worker.launched.sound,
                candidate.worker.ticket,
                &candidate.endpoint,
                clock,
            )?;
            candidate.audio_started = true;
        }
        Ok(())
    }

    /// Before `RetiringOld`: whether the candidate can still replace the
    /// running generation next to it. Memory below the reserve, or the
    /// group's sound lost while the candidate prepared, gives way to
    /// break-before-make (decision `shared/group-candidate-fit`). A member
    /// without its output (monitor unplugged before or during the switch)
    /// only waits for it (decision `shared/group-candidate-absent-output`);
    /// with no member output left the candidate ends (decision
    /// `shared/group-candidate-output-lost`). None of these is a refusal of
    /// the assignment.
    fn candidate_still_possible(&self, candidate: &mut GroupWorker, now: Instant) -> Result<()> {
        if let Some(fit) = &mut candidate.fit
            && !fit.memory_ok(now)
        {
            bail!(CandidateFallback::Resource(
                "available memory fell below the reserve while the candidate prepared".into()
            ));
        }
        if candidate.audio_started
            && !self.generation_audio_held(&candidate.owner.output, candidate.worker.ticket.request)
        {
            bail!(CandidateFallback::Resource(
                "the group's sound ended while the candidate prepared next to it".into()
            ));
        }
        let any_output = candidate.members.iter().any(|member| {
            !member.stop_requested
                && self.group_output_present(
                    &candidate.specification.id,
                    &member.expected.address.output,
                )
        });
        if !any_output {
            bail!(CandidateFallback::OutputLost);
        }
        Ok(())
    }

    /// Whether member output `output` of group `id` is connected, as far as
    /// the manager knows: a root bound it (`Present`), or it went away
    /// (`Absent`). An output no root has bound since the manager started
    /// (`Unknown`, a monitor unplugged before the start) counts as connected
    /// only while the running generation's member on it shows or prepares:
    /// the running root sees every connected output, and a member that waits
    /// is waiting for its output (decision `shared/group-candidate-absent-output`).
    pub(super) fn group_output_present(&self, id: &str, output: &str) -> bool {
        use crate::manager::Connection;
        match self.state.outputs.get(output).map(|state| state.connection) {
            Some(Connection::Present) => true,
            Some(Connection::Absent) | None => false,
            // A merge candidate's output shows another process (transition
            // 1 of decision `shared/auto-topology`): connected.
            Some(Connection::Unknown) if self.shown_outside(id, output) => true,
            Some(Connection::Unknown) => self.groups.get(id).is_some_and(|running| {
                running.members.iter().any(|member| {
                    member.expected.address.output == output
                        && !member.stop_requested
                        && matches!(
                            member.stage,
                            MemberStage::Preparing
                                | MemberStage::Prepared
                                | MemberStage::Submitted
                                | MemberStage::Confirming
                                | MemberStage::Active
                        )
                })
            }),
        }
    }

    /// Sends `shared-stop-member` to every member of the running generation
    /// `candidate` replaces; its root retires by itself once they detached.
    fn retire_replaced(&mut self, candidate: &GroupWorker) -> Result<()> {
        // The outputs that joined from other processes leave them now
        // (transition 1 of decision `shared/auto-topology`): an independent
        // worker retires, another group's member detaches.
        let joined: Vec<String> = candidate
            .members
            .iter()
            .filter(|member| !member.stop_requested)
            .map(|member| member.expected.address.output.clone())
            .collect();
        let released = self.release_displaced(&candidate.specification.id, &joined);
        let Some(replaces) = candidate.replaces else {
            return released;
        };
        let id = &candidate.specification.id;
        let Some(running) = self
            .groups
            .get_mut(id)
            .filter(|running| running.worker.ticket.request == replaces)
        else {
            return released;
        };
        running.worker.trace_handoff(&format!(
            "retired-by-candidate:{}",
            candidate.worker.ticket.request
        ));
        let mut result = released;
        let mut left = Vec::new();
        for index in 0..running.members.len() {
            if running.members[index].stop_requested {
                continue;
            }
            let output = &running.members[index].expected.address.output;
            if !joined.contains(output) {
                left.push(output.clone());
            }
            let nonce = self
                .revision
                .checked_add(1)
                .context("member stop nonce exhausted")?;
            result = crate::web::finish(result, running.stop_member(index, nonce));
        }
        // An output the plan already took out of this group was still shown by
        // it, so its own launch had nothing to do; now it has.
        for output in left {
            self.owe_separated_output(&output);
        }
        result
    }

    /// The generation `candidate` replaces is still in `groups`, or a
    /// process the candidate's outputs joined from (transition 1 of decision
    /// `shared/auto-topology`) still holds one of them.
    fn replaced_alive(&self, candidate: &GroupWorker) -> bool {
        let id = &candidate.specification.id;
        self.replaced_group_root(candidate).is_some()
            || candidate.members.iter().any(|member| {
                !member.stop_requested && self.held_outside(id, &member.expected.address.output)
            })
    }

    pub(super) fn replaced_group_root(&self, candidate: &GroupWorker) -> Option<u64> {
        let request = candidate.replaces?;
        self.groups
            .get(candidate.process_id())
            .filter(|running| running.worker.ticket.request == request)
            .map(|_| request)
    }

    /// The candidate of group `id` presented and the running generation is
    /// gone: it becomes the group's generation. Its members' tickets take the
    /// running slots; the next poll commits them and permits sound like any
    /// generation's (`advance_group`).
    #[allow(
        dead_code,
        reason = "contract of decision `shared/group-make-before-break`: chunk 3 calls it; the poll commits through commit_candidate"
    )]
    pub(crate) fn commit_group_candidate(&mut self, id: &str) -> Result<()> {
        let candidate = self
            .group_candidates
            .remove(id)
            .context("no candidate to commit")?;
        self.commit_candidate(candidate)
    }

    /// At least one live member remains, and each live member can take its
    /// running slot. Stopped members only remain to finish their retirement.
    fn candidate_promotable(&self, candidate: &GroupWorker) -> bool {
        let live_members = || {
            candidate
                .members
                .iter()
                .filter(|member| !member.stop_requested)
        };
        !candidate.stopping
            && live_members().next().is_some()
            && live_members().all(|member| {
                let address = &member.expected.address;
                self.state
                    .outputs
                    .get(&address.output)
                    .is_some_and(|output| {
                        output.pending.is_none()
                            && output
                                .candidate
                                .as_ref()
                                .is_some_and(|pending| pending.ticket == address.ticket)
                    })
            })
    }

    fn commit_candidate(&mut self, mut candidate: GroupWorker) -> Result<()> {
        let id = candidate.specification.id.clone();
        if candidate.candidate_phase != Some(CandidatePhase::Confirming)
            || self.replaced_alive(&candidate)
            || self.groups.contains_key(&id)
        {
            self.group_candidates.insert(id, candidate);
            bail!("the candidate is not ready to commit");
        }
        // Every remaining member ticket moves, or none does.
        if !self.candidate_promotable(&candidate) {
            self.group_candidates.insert(id, candidate);
            bail!("a running member still holds its ticket next to the candidate");
        }
        let promoted = candidate
            .members
            .iter()
            .filter(|member| !member.stop_requested)
            .try_for_each(|member| {
                let address = &member.expected.address;
                self.state
                    .promote_candidate(&address.output, address.ticket)
            });
        if let Err(error) = promoted {
            // Not dropped with the error: the candidate stays supervised.
            self.group_candidates.insert(id, candidate);
            return Err(error);
        }
        candidate.candidate_phase = None;
        candidate.terminal.candidate_promoted = true;
        candidate.replaces = None;
        candidate.dirty = true;
        candidate.worker.trace_handoff("candidate-committed");
        self.groups.insert(id, candidate);
        Ok(())
    }

    /// Refuses the candidate of group `id` before `RetiringOld`: it retires,
    /// the running generation stays and the assignment is rejected
    /// (`reject_assignment`, code `activation-failed`).
    pub(crate) fn abort_group_candidate(&mut self, id: &str, reason: &str) -> Result<()> {
        self.group_candidates
            .get(id)
            .context("no candidate to abort")?
            .ensure_candidate_abortable(reason)?;
        let mut candidate = self
            .group_candidates
            .remove(id)
            .context("no candidate to abort")?;
        let aborted = self.abort_candidate(
            &mut candidate,
            wlr_control::protocol::RejectedCode::ActivationFailed,
            reason,
        );
        self.group_candidates.insert(id.to_owned(), candidate);
        aborted
    }

    /// The candidate retires before `RetiringOld`: its root is stopped, its
    /// member tickets are dropped and the assignment is rejected with
    /// `code`. Nothing of the running generation is touched.
    fn abort_candidate(
        &mut self,
        candidate: &mut GroupWorker,
        code: wlr_control::protocol::RejectedCode,
        reason: &str,
    ) -> Result<()> {
        if candidate.stopping {
            return Ok(());
        }
        debug_assert!(
            !candidate.candidate_took_over(),
            "a candidate past RetiringOld fails as a group, it is not aborted"
        );
        let id = candidate.specification.id.clone();
        let request = candidate.worker.ticket.request;
        eprintln!("manager shared group {id}: candidate generation {request} retires: {reason}");
        candidate.error.get_or_insert_with(|| {
            crate::manager::problem(wlr_control::protocol::ProblemCode::ActivationFailed, reason)
        });
        candidate
            .worker
            .error
            .get_or_insert_with(|| reason.to_owned());
        let stopped = candidate.stop();
        self.release_candidate(candidate, reason);
        for member in &mut candidate.members {
            let address = &member.expected.address;
            self.state.cancel_candidate(&address.output, address.ticket);
            if !member_detached(member) && !member.stop_requested {
                member.stage = MemberStage::Failed;
                member.deadline = None;
                member.expected.current = None;
                member.expected.current_lane = None;
            }
        }
        candidate.worker.trace_handoff("candidate-aborted");
        // The outputs whose current change this candidate carries: a
        // candidate of an older assignment ends nobody's change.
        let outputs = self.generation_outputs(candidate);
        let rejected = self.reject_outputs(&outputs, code, reason)?;
        // A newer command, a stop or a fallback holds the armed fallback
        // (`holding_fallback`): that is no refusal of the assignment.
        eprintln!(
            "manager shared group {id}: candidate generation {request} {}; the running generation stays",
            if rejected {
                "refused, the assignment is rolled back"
            } else {
                "retired without a refusal"
            }
        );
        if !rejected {
            self.fail_outputs(&outputs, code, reason);
            if !outputs.is_empty() {
                // The owed launch ran and failed on its own: the same launch
                // would fail again (decision
                // `shared/no-candidate-without-output`).
                self.launches.remove(&Launch::Group(id.clone()));
            }
        }
        if let Err(error) = stopped
            && !peer_gone(&error)
        {
            eprintln!("manager shared group {id}: stopping the refused candidate: {error:#}");
        }
        Ok(())
    }

    /// What a retiring candidate gives back besides its root and member
    /// tickets: its held scope is closed (its extinction is its own
    /// generation's history, decision `shared/group-candidate-generation-scope`)
    /// and only its own sound is released; the running generation's plays on.
    fn release_candidate(&mut self, candidate: &GroupWorker, reason: &str) {
        let request = candidate.worker.ticket.request;
        self.recovery
            .close(candidate.worker.ticket, reason, Instant::now());
        if candidate.audio_started {
            self.release_group_audio(&candidate.owner.output, request);
        } else {
            self.recovery.abort_unsubmitted_audio(request);
        }
        // A sound whose generation is gone meanwhile (it crashed while the
        // candidate prepared) has no owner left once the candidate's
        // preparation is cancelled.
        let id = &candidate.specification.id;
        if let Some(owner) = self.group_audio_owner(&candidate.owner.output)
            && !self.groups.get(id).is_some_and(|group| {
                group.worker.ticket.request == owner && !group.stopping && !group.crashed
            })
        {
            self.release_group_audio(&candidate.owner.output, owner);
        }
    }

    /// Why the candidate of `worker` that failed with `error` gives way;
    /// `None`: its wallpaper is refused.
    fn candidate_fallback(
        &self,
        error: &anyhow::Error,
        reason: &str,
        worker: &Worker,
    ) -> Option<CandidateFallback> {
        if self.failed_for_the_display(worker) {
            return Some(CandidateFallback::DisplayLost);
        }
        let known = error.downcast_ref::<CandidateFallback>().cloned();
        known.or_else(|| {
            resource_failure(reason, worker).then(|| CandidateFallback::Resource(reason.to_owned()))
        })
    }

    /// One poll of every candidate generation (`poll_groups`).
    fn poll_group_candidates(&mut self) -> Result<()> {
        let mut result = Ok(());
        let mut fallbacks = Vec::new();
        let mut refused = Vec::new();
        let ids: Vec<_> = self.group_candidates.keys().cloned().collect();
        for id in ids {
            let Some(mut candidate) = self.group_candidates.remove(&id) else {
                continue;
            };
            let signal_shutdown = self.recovery.signal_shutdown();
            let polled = if signal_shutdown {
                self.observe_group_shutdown(&mut candidate)
            } else {
                self.advance_group_candidate(&mut candidate)
            };
            self.recovery.note(&candidate.worker);
            if signal_shutdown {
                result = crate::web::finish(result, polled);
                if self.signal_group_retired(&candidate) {
                    result = crate::web::finish(result, self.record_group_shutdown(&mut candidate));
                    self.release_group_removals(&candidate);
                    continue;
                }
                self.group_candidates.insert(id, candidate);
                continue;
            }
            if let Err(error) = polled {
                let reason = bounded(&error);
                if candidate.stopping {
                    // Already stopping: its retirement is proven by its scope.
                    eprintln!("manager shared group {id}: retiring candidate: {reason}");
                } else if candidate.candidate_took_over() {
                    // The running members are gone already: a failure of
                    // the group, as for any generation before its first
                    // committed frame.
                    for member in &candidate.members {
                        let address = &member.expected.address;
                        self.state.cancel_candidate(&address.output, address.ticket);
                    }
                    // Its errors are collected, not returned here: the
                    // candidate goes back to its map below and stays
                    // supervised until its root has exited.
                    result =
                        crate::web::finish(result, self.fail_group(&mut candidate, reason, None));
                } else if let Some(refusal) = candidate.terminal.refused.clone() {
                    // Content unfit for a Shared process: no refusal of the
                    // assignment; the outputs run separately once it is back
                    // in its map (decision `shared/auto-topology`, transition 7).
                    let members = candidate
                        .members
                        .iter()
                        .map(|member| member.expected.address.output.clone())
                        .collect::<Vec<_>>();
                    let recipe = candidate.specification.members[0].clone();
                    refused.push((id.clone(), members, recipe, refusal));
                } else if let Some(fallback) =
                    self.candidate_fallback(&error, &reason, &candidate.worker)
                {
                    // Not a refusal: the transition retires the candidate
                    // without a rejection once it is back in its map.
                    fallbacks.push((id.clone(), fallback));
                } else {
                    let code = if error.is::<CandidateTimeout>() {
                        wlr_control::protocol::RejectedCode::ActivationTimeout
                    } else {
                        wlr_control::protocol::RejectedCode::ActivationFailed
                    };
                    result = crate::web::finish(
                        result,
                        self.abort_candidate(&mut candidate, code, &reason),
                    );
                }
            }
            // Its own generation in the group's scope, not the shared key:
            // the running generation holds that too.
            let request = candidate.worker.ticket.request;
            let retired = candidate.stopping
                && candidate.worker.exit.is_some()
                && !self.recovery.has_generation(request)
                && !self.generation_audio_held(&candidate.owner.output, request);
            if retired {
                if candidate.crashed && candidate.candidate_took_over() {
                    for member in &candidate.members {
                        let address = &member.expected.address;
                        if member.doubt.is_some() {
                            result = crate::web::finish(
                                result,
                                self.state.finish_group_member_retirement(
                                    &address.output,
                                    address.ticket,
                                ),
                            );
                        }
                    }
                }
                self.release_group_removals(&candidate);
                eprintln!(
                    "manager shared group {id}: candidate generation {} retired",
                    candidate.worker.ticket.request
                );
                continue;
            }
            let dirty = std::mem::take(&mut candidate.dirty);
            if candidate.candidate_phase == Some(CandidatePhase::Confirming)
                && !self.replaced_alive(&candidate)
                && !self.groups.contains_key(&id)
                && (candidate.clock.is_none() || candidate.audio_started)
                && self.candidate_promotable(&candidate)
            {
                result = crate::web::finish(result, self.commit_candidate(candidate));
            } else {
                self.group_candidates.insert(id, candidate);
            }
            if dirty && self.quiesce.is_none() {
                result = crate::web::finish(result, self.persist(None, true));
            }
        }
        for (id, members, recipe, refusal) in refused {
            result = crate::web::finish(
                result,
                self.group_candidate_refused_content(&id, &members, &recipe, &refusal),
            );
        }
        for (id, fallback) in fallbacks {
            eprintln!("manager shared group {id}: candidate gives way: {fallback}");
            let step = match fallback {
                CandidateFallback::Resource(_) => self.group_candidate_resource_failure(&id),
                CandidateFallback::OutputLost | CandidateFallback::DisplayLost => {
                    self.group_candidate_waits(&id, &fallback.to_string())
                }
            };
            result = crate::web::finish(result, step);
        }
        result
    }
}

/// A candidate before `RetiringOld` gives way without a refusal of the
/// assignment (decisions `shared/group-make-before-break`,
/// `shared/group-candidate-output-lost`,
/// `manager/compositor-loss-is-a-restart`).
#[derive(Debug, Clone)]
enum CandidateFallback {
    /// Out of memory, device lost, memory below the reserve: the one retry is
    /// break-before-make.
    Resource(String),
    /// No member output is left.
    OutputLost,
    /// There is no display to show it on.
    DisplayLost,
}
impl std::fmt::Display for CandidateFallback {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resource(reason) => write!(formatter, "resource failure: {reason}"),
            Self::OutputLost => write!(formatter, "no member output is left"),
            Self::DisplayLost => write!(formatter, "the compositor is gone"),
        }
    }
}
impl std::error::Error for CandidateFallback {}

/// The candidate failed for lack of a resource, not because of its
/// wallpaper: out of memory, a lost GPU device, or its root killed by
/// SIGKILL while nobody stopped it (the kernel's OOM killer). These get the
/// one break-before-make retry instead of a refusal.
fn resource_failure(reason: &str, worker: &Worker) -> bool {
    use std::os::unix::process::ExitStatusExt;
    let reason = reason.to_ascii_lowercase();
    let named = [
        "out of memory",
        "out-of-memory",
        "outofmemory",
        "oom-kill",
        "oom killer",
        "device lost",
        "device is lost",
        "devicelost",
        "lost device",
    ]
    .iter()
    .any(|marker| reason.contains(marker));
    named || worker.exit.is_some_and(|exit| exit.signal() == Some(9))
}

/// The candidate did not prepare within [`CANDIDATE_PREPARE_DEADLINE`]: its
/// refusal is recorded as `activation-timeout`.
#[derive(Debug)]
struct CandidateTimeout {
    /// Outputs of the members that were not `Prepared`.
    unprepared: Vec<String>,
}
impl std::fmt::Display for CandidateTimeout {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "candidate generation did not prepare within {} s",
            CANDIDATE_PREPARE_DEADLINE.as_secs()
        )?;
        if !self.unprepared.is_empty() {
            write!(formatter, " (not prepared: {})", self.unprepared.join(", "))?;
        }
        Ok(())
    }
}

impl std::error::Error for CandidateTimeout {}

/// Sends `Activate` to every candidate member that is `Prepared` and not
/// being stopped; its presentation gate starts.
fn activate_prepared_members(candidate: &mut GroupWorker, now: Instant) -> Result<()> {
    let mut messages = Vec::new();
    for member in &mut candidate.members {
        if member.stage != MemberStage::Prepared || member.stop_requested {
            continue;
        }
        messages.push(member.activate(now)?);
    }
    if !messages.is_empty() {
        candidate.dirty = true;
    }
    for message in messages {
        candidate.send(message)?;
    }
    Ok(())
}

pub(crate) fn project_enabled_specification(
    mut specification: GroupSpecification,
    enabled: &BTreeSet<String>,
) -> Result<GroupSpecification> {
    ensure!(
        !enabled.is_empty()
            && enabled.len() < specification.members.len()
            && enabled.iter().all(|name| specification
                .members
                .iter()
                .any(|member| &member.output == name)),
        "invalid private automatic subset"
    );
    specification
        .members
        .retain(|member| enabled.contains(&member.output));
    Ok(specification)
}

/// The member gave its output back (decision
/// `groups/removed-member-releases-own-output`) and an independent worker,
/// running or starting, now owns that output.
fn released_to_independent(
    member: &GroupMember,
    active: &BTreeMap<String, Worker>,
    candidates: &BTreeMap<String, Worker>,
) -> bool {
    let name = member.expected.address.output.as_str();
    member_detached(member) && (active.contains_key(name) || candidates.contains_key(name))
}

fn member_detached(member: &GroupMember) -> bool {
    matches!(
        member.stage,
        MemberStage::Detached | MemberStage::CancelledUnbound | MemberStage::ReleasedAfterFailure
    )
}

/// Why a root ended on its own: what its receipt said, else `unreported`. A
/// root that cannot open its wallpaper ends before any member could say so.
fn root_end<'worker>(worker: &'worker Worker, unreported: &'worker str) -> &'worker str {
    worker.error.as_deref().unwrap_or(unreported)
}

fn live_independent_worker(worker: &Worker) -> bool {
    worker.exit.is_none()
        && !worker.closed
        && !matches!(
            worker.stage,
            Stage::Retiring | Stage::Failed | Stage::CleanupUnconfirmed
        )
}

impl Server {
    /// The separating member stopped supplying this output. An obsolete
    /// process may still hold it while retiring, so let the normal launch
    /// queue wait for its cleanup.
    fn owe_separated_output(&mut self, name: &str) {
        let Some(desired) = self.desired.get(name) else {
            return;
        };
        if self.quiesce.is_some()
            || !self.enabled.contains(name)
            || self.desired_group_of(name).is_some()
        {
            return;
        }
        let independently_covered = self.state.outputs.get(name).is_some_and(|output| {
            (output.confirmed.as_ref() == Some(desired)
                && self.active.get(name).is_some_and(live_independent_worker))
                || self
                    .candidates
                    .get(name)
                    .filter(|worker| live_independent_worker(worker))
                    .is_some_and(|worker| {
                        [output.pending.as_ref(), output.candidate.as_ref()]
                            .into_iter()
                            .flatten()
                            .any(|slot| slot.ticket == worker.ticket && &slot.assignment == desired)
                    })
        });
        if !independently_covered {
            self.queue_output_launch(name);
        }
    }

    /// The running member on `name` of a group that is being separated
    /// after its candidate refused its content (decision
    /// `shared/refusal-cache`): group id and member index. It shows until
    /// the separate process of `name` presents.
    pub(crate) fn separating_member(&self, name: &str) -> Option<(String, usize)> {
        self.separating.iter().find_map(|id| {
            let group = self
                .groups
                .get(id)
                .filter(|group| !group.stopping && !group.crashed)?;
            let index = group.members.iter().position(|member| {
                member.expected.address.output == name
                    && !member.stop_requested
                    && !member_detached(member)
                    && member.stage != MemberStage::Failed
            })?;
            Some((id.clone(), index))
        })
    }
    /// A departing Shared member cannot satisfy a separate output that needs
    /// input for an exclusive pointer consumer.
    pub(super) fn pointer_needs_separate(&self, assignment: &Assignment) -> bool {
        self.pointer_wanted(assignment)
            && self.desired_group_of(&assignment.output).is_none()
            && self.assignment_pointer_use(assignment).exclusive()
    }

    /// A running Shared member shows the wanted assignment, including after
    /// a live edit or a rollback to its recipe during separation.
    pub(crate) fn group_member_shows(&self, name: &str, assignment: &Assignment) -> bool {
        assignment.output == name
            && self.showing_member(assignment).is_some()
            && !self.pointer_needs_separate(assignment)
            && !self.refused(assignment, &super::topology::ProjectFacts::default())
    }
    /// The running group member on `name`. A detached member does not
    /// count once the output runs as an independent output again
    /// (set-group-members, dissolve-group).
    fn group_member_on(&self, name: &str) -> Option<&GroupMember> {
        self.groups
            .values()
            .flat_map(|group| {
                group.members.iter().filter(move |member| {
                    !(self.separating.contains(&group.specification.id) && member_detached(member))
                })
            })
            .filter(|member| !released_to_independent(member, &self.active, &self.candidates))
            .find(|member| member.expected.address.output == name)
    }
    /// The launch of the Shared process that shows `name`.
    pub(super) fn group_ticket_of(&self, name: &str) -> Option<Ticket> {
        self.group_member_on(name)?;
        self.groups
            .values()
            .find(|group| {
                group.members.iter().any(|member| {
                    member.expected.address.output == name && !member_detached(member)
                })
            })
            .map(|group| group.worker.ticket)
    }
    /// The process of the Shared member on `name`.
    pub(super) fn group_worker_of(&mut self, name: &str) -> Option<&mut Worker> {
        self.group_member_on(name)?;
        self.groups
            .values_mut()
            .find(|group| {
                group.members.iter().any(|member| {
                    member.expected.address.output == name && !member_detached(member)
                })
            })
            .map(|group| &mut group.worker)
    }
    /// Whether the Shared member on `name` waits for its monitor; `None`
    /// without a member there. An `Active` member whose surface is not
    /// bound yet does not wait: the binding is not the connection (report
    /// K7 (a)).
    pub(super) fn group_member_waits(&self, name: &str) -> Option<bool> {
        self.group_member_on(name)
            .map(|member| member.stage == MemberStage::Waiting)
    }
    /// The desired Shared group that `output` is a member of.
    pub(super) fn desired_group_of(&self, output: &str) -> Option<String> {
        self.shared_desired.as_ref().and_then(|shared| {
            shared
                .specifications()
                .into_iter()
                .find(|group| group.members.iter().any(|member| member.output == output))
                .map(|group| group.id)
        })
    }
    /// Make-before-break candidates a Shared quiesce aborts once accepted:
    /// those before `RetiringOld` (decision
    /// `shared/group-candidate-generation-scope`). Group id and request.
    pub(super) fn quiesce_abortable_candidates(&self) -> Vec<(String, u64)> {
        self.group_candidates
            .iter()
            .filter(|(_, candidate)| {
                !matches!(
                    candidate.candidate_phase,
                    Some(CandidatePhase::RetiringOld | CandidatePhase::Confirming)
                )
            })
            .map(|(id, candidate)| (id.clone(), candidate.worker.ticket.request))
            .collect()
    }
    /// Some candidate is past `RetiringOld`: the running generation is
    /// already leaving, so a quiesce waits for the commit instead.
    pub(super) fn group_candidate_committing(&self) -> bool {
        self.group_candidates.values().any(|candidate| {
            !candidate.stopping
                && matches!(
                    candidate.candidate_phase,
                    Some(CandidatePhase::RetiringOld | CandidatePhase::Confirming)
                )
        })
    }
    /// An accepted Shared quiesce aborts every candidate before
    /// `RetiringOld`: no rejection and no rollback of `desired` — the
    /// assignment stays wanted and the next start launches it — and nothing
    /// is persisted (the certificate saves the accepted state). The running
    /// generation then quiesces as usual; the candidate's retirement is
    /// awaited and proven like the others'.
    pub(super) fn abort_candidates_for_quiesce(&mut self) {
        for (id, _) in self.quiesce_abortable_candidates() {
            self.launches.remove(&Launch::Group(id.clone()));
            let Some(mut candidate) = self.group_candidates.remove(&id) else {
                continue;
            };
            if !candidate.stopping {
                eprintln!(
                    "manager shared group {id}: candidate generation {} stops with the service; the assignment stays desired",
                    candidate.worker.ticket.request
                );
                // Send the IPC stop with the other roots under the shutdown deadline.
                let stopped = candidate.request_stop();
                self.release_candidate(&candidate, "service quiesce");
                for member in &mut candidate.members {
                    let address = &member.expected.address;
                    self.state.cancel_candidate(&address.output, address.ticket);
                    if !member_detached(member) && !member.stop_requested {
                        member.stage = MemberStage::Failed;
                        member.deadline = None;
                        member.expected.current = None;
                        member.expected.current_lane = None;
                    }
                }
                candidate
                    .worker
                    .trace_handoff("candidate-aborted-by-quiesce");
                if let Err(error) = stopped
                    && !peer_gone(&error)
                {
                    eprintln!("manager shared group {id}: stopping the candidate: {error:#}");
                }
            }
            self.group_candidates.insert(id, candidate);
        }
    }
    pub(super) fn shared_quiesce_generations(&self) -> Vec<u64> {
        self.groups
            .values()
            .map(|group| group.worker.ticket.request)
            .collect()
    }
    /// The shutdown behind a quiesce can stop every Shared process and prove
    /// its end. A live root can be stopped at any stage of its start or of a
    /// change: it answers with its own receipts, as an independent process
    /// does (decision `manager/quiesce-stops-a-shared-start`). One that ends
    /// already, or failed, has receipts of an end nobody asked for, so the
    /// quiesce waits until it is gone.
    pub(super) fn shared_groups_quiesce_ready(&self) -> bool {
        let roots = self
            .groups
            .values()
            .chain(self.group_candidates.values())
            .map(|group| group.worker.ticket.request)
            .collect();
        self.recovery
            .groups_settled(&roots, &self.quiesce_abortable_candidates())
            && !self.audio.keys().any(|key| {
                controller_audio::group_id(key).is_some_and(|id| {
                    !self.groups.contains_key(id) && !self.group_candidates.contains_key(id)
                })
            })
            && self.groups.values().all(|group| {
                !group.stopping
                    && !group.crashed
                    && group.error.is_none()
                    && group.source_clean.is_none()
                    && !group.worker.closed
                    && group.worker.exit.is_none()
                    && group.worker.clean.is_none()
                    && group.worker.error.is_none()
                    && group.worker.stop_error.is_none()
                    // The generation's scope proves its end: the root's scope of
                    // a Scene/Video group, the browser scope of a Web group whose
                    // root lies outside it (decision `shared/web-groups`).
                    && self.recovery.proves_extinction(group.worker.ticket)
            })
    }
    pub(super) fn validate_shared_quiescent_terminal(&self) -> Result<()> {
        ensure!(
            self.groups.is_empty()
                && self.group_candidates.is_empty()
                && self.audio.is_empty()
                && !self.recovery.has_owners(),
            "Shared quiescence still owns roots/audio/scopes"
        );
        for generation in &self.quiesce_groups {
            let terminal = self
                .group_terminal
                .iter()
                .find(|record| record.generation == *generation)
                .context("missing exact Shared terminal receipt")?;
            let value = &terminal.value;
            ensure!(
                value["completion"] == "clean-retirement"
                    && value["source_confirmed"] == true
                    && value["clean_ack"] == true
                    && value["process_exit"] == json!({"kind":"exit-code","code":0})
                    && value["scope_terminal"]["kind"] == "clean-scope-retired"
                    && value["scope_terminal"]["clean_receipt"] == true
                    && value["scope_terminal"]["request"] == *generation
                    && value["scope_terminal"]["root_exit"] == value["process_exit"]
                    && (value["audio_started"] != true
                        || (value["audio_terminal"]["kind"] == "actor-joined"
                            && value["audio_terminal"]["request"] == *generation
                            // The group's actor: started by this generation
                            // or handed over from an earlier one.
                            && value["audio_terminal"]["actor_epoch"]
                                .as_u64()
                                .is_some_and(|actor| actor <= *generation)
                            // A sound detached while running ended with its
                            // fault before the stop (decision `groups/sound-failure-keeps-picture`).
                            && (value["audio_terminal"]["operational_fault"].is_null()
                                || value["audio_detached"] == true))),
                "Shared retirement lacks genuine source/native/root/audio/scope cleanup"
            );
        }
        Ok(())
    }
    pub(super) fn group_history(&self) -> Vec<Value> {
        self.group_terminal
            .iter()
            .map(|record| record.value.clone())
            .collect()
    }
    fn retain_group_terminal(&mut self, group: &GroupWorker, completion: Completion) {
        let generation = group.worker.ticket.request;
        if self
            .group_terminal
            .iter()
            .any(|record| record.generation == generation)
        {
            return;
        }
        let mut value = group.status(None);
        value["historical"] = json!(true);
        value["completion"] = json!(completion.name());
        value["audio_started"] = json!(group.audio_started);
        value["source_confirmed"] = json!(group.source_confirmed());
        value["scope_terminal"] = json!(group.terminal.scope);
        value["audio_terminal"] = json!(group.terminal.audio);
        value["audio_detached"] = json!(group.terminal.audio_detached);
        self.group_terminal
            .push_back(TerminalRecord { generation, value });
        while self.group_terminal.len() > 8 {
            self.group_terminal.pop_front();
        }
    }
    /// Called only from the existing actual held-scope retirement paths.
    pub(super) fn observe_group_scope(&mut self, output: &str, request: u64, receipt: Value) {
        if receipt["request"] != request || receipt["output"] != output {
            return;
        }
        // The candidate's own scope, or either generation of a group
        // switching (decision `shared/group-candidate-generation-scope`).
        if let Some(group) = self
            .groups
            .values_mut()
            .chain(self.group_candidates.values_mut())
            .find(|group| group.owner.output == output && group.worker.ticket.request == request)
        {
            group.terminal.scope.get_or_insert(receipt);
        }
    }
    /// Called only after Output::poll_join returns its actual Retirement.
    pub(super) fn observe_group_audio(
        &mut self,
        output: &str,
        request: u64,
        actor: u64,
        fault: Option<&str>,
    ) {
        // The group's one actor (decision `audio/owner-per-group`) may have
        // been started by an earlier generation: after a make-before-break
        // handoff its epoch is not the generation's request.
        if let Some(group) = self
            .groups
            .values_mut()
            .chain(self.group_candidates.values_mut())
            .find(|group| {
                group.owner.output == output
                    && group.worker.ticket.request == request
                    // Never an actor started after this generation.
                    && actor <= request
            })
        {
            group.terminal.audio.get_or_insert_with(|| {
                let (fault,truncated)=match fault {
                    None=>(None,false),
                    Some(fault)=>{
                        let mut chars=fault.chars();
                        let prefix=chars.by_ref().take(1024).collect::<String>();
                        (Some(prefix),chars.next().is_some())
                    }
                };
                json!({"kind":"actor-joined","request":request,
                "actor_epoch":actor,"operational_fault":fault,"operational_fault_truncated":truncated})
            });
        }
    }
    /// Restart state of a configured group the user still has enabled.
    pub(super) fn group_restart(&self, id: &str) -> Option<wlr_control::protocol::ProcessRestart> {
        let specification = self
            .shared_desired
            .as_ref()?
            .specifications()
            .into_iter()
            .find(|specification| specification.id == id)?;
        let wanted = specification
            .members
            .iter()
            .any(|member| self.enabled.contains(&member.output));
        let project = specification.members.first()?.project.display().to_string();
        wanted
            .then(|| {
                self.recovery
                    .restart_status(&format!("@shared:{id}"), project)
            })
            .flatten()
    }
    /// The automatic restart of `name`'s group is under way (retiring or
    /// waiting for its backoff): its members' recovery requirement is the
    /// restart's, not an action for the user (decision `groups/auto-restart-outputs-failed`).
    pub(super) fn group_restart_pending(&self, name: &str) -> bool {
        use wlr_control::protocol::RestartState;
        self.desired_group_of(name)
            .and_then(|id| self.group_restart(&id))
            .is_some_and(|restart| {
                matches!(
                    restart.state,
                    RestartState::Retiring | RestartState::Waiting
                )
            })
    }
    /// Why a retired group needs explicit `recover`, if its restart gave up.
    fn group_fault(&self, id: &str) -> Option<wlr_control::protocol::Problem> {
        use wlr_control::protocol::{ProblemCode, RestartState};
        if self.groups.contains_key(id) {
            return None;
        }
        let restart = self.group_restart(id)?;
        let reason = restart
            .reason
            .as_ref()
            .and_then(|reason| reason.message.as_deref())
            .unwrap_or("unknown");
        let (code, message) = match restart.state {
            RestartState::Exhausted => (
                ProblemCode::RestartExhausted,
                format!(
                    "automatic restart stopped: the process of project {} failed {} times in a row ({} within an hour); last failure: {reason}; run `manager recover` to start it again",
                    restart.project, restart.failures, restart.window_failures
                ),
            ),
            RestartState::Blocked => (
                ProblemCode::RestartBlocked,
                format!(
                    "the process of project {} failed before its first frame, a restart would repeat it; last failure: {reason}; fix the cause, then run `manager recover`",
                    restart.project
                ),
            ),
            RestartState::Retiring | RestartState::Waiting | RestartState::Restarted => {
                return None;
            }
        };
        Some(crate::manager::problem(code, &message))
    }
    /// [`Self::group_fault`] of the configured group that has `name` as member.
    /// An output shown by another process, or one whose group is about to
    /// launch, does not wait for `recover`.
    pub(super) fn group_member_fault(&self, name: &str) -> Option<wlr_control::protocol::Problem> {
        if self.other_process_shows(name) {
            return None;
        }
        self.shared_desired
            .as_ref()?
            .specifications()
            .into_iter()
            .find(|specification| specification.members.iter().any(|m| m.output == name))
            .filter(|specification| {
                !self
                    .launches
                    .contains(&Launch::Group(specification.id.clone()))
            })
            .and_then(|specification| self.group_fault(&specification.id))
    }
    /// The failure or warning of the running Shared process of group `id`,
    /// shown on each of its outputs as `last_failure` (the former
    /// `groups[].error`): its own error, else the sound it runs without
    /// (`audio-disabled-after-failures: …`).
    pub(super) fn group_warning(&self, id: &str) -> Option<wlr_control::protocol::Problem> {
        let group = self
            .groups
            .values()
            .find(|group| group.specification.id == id)?;
        group.error.clone().or_else(|| {
            (!group.stopping)
                .then(|| self.group_audio_warning(id).map(|(warning, _)| warning))
                .flatten()
        })
    }
    /// The warning of an independent output whose sound was detached in
    /// place after its failures (decision
    /// `audio/independent-sound-failure-keeps-picture`): the picture runs
    /// without sound, shown as `last_failure` like a Shared process's
    /// (decision `protocol/status-error-codes`). Gone with the worker or its
    /// next sound.
    pub(super) fn output_audio_warning(
        &self,
        name: &str,
    ) -> Option<wlr_control::protocol::Problem> {
        let detached = self.active.get(name)?.audio_detached.as_ref()?;
        Some(crate::manager::bounded_problem(
            wlr_control::protocol::ProblemCode::AudioDisabledAfterFailures,
            &format!(
                "the sound of output {name} failed, the picture keeps running without sound; last sound failure: {}; apply, start, recover, another wallpaper or a volume change turns the sound back on",
                detached.reason
            ),
        ))
    }
    /// Generation of the running group process with this id.
    pub(super) fn group_generation(&self, id: &str) -> Option<u64> {
        self.groups
            .values()
            .find(|group| group.specification.id == id)
            .map(|group| group.worker.ticket.request)
    }
    /// Earliest member gate deadline over every group: the manager loop sleeps
    /// until it instead of polling on a fixed tick.
    pub(super) fn group_member_deadline(&self) -> Option<Instant> {
        self.groups
            .values()
            .flat_map(|group| &group.members)
            .flat_map(|member| {
                let wait = member.doubt.as_ref().and_then(Doubt::wait_ends);
                [member.deadline, wait]
            })
            .flatten()
            .min()
    }
    /// Whether some member is between stages (preparing, activating,
    /// retiring). The manager loop keeps polling those on its tick; settled
    /// members (active, waiting for output, stopped, failed) wake it only by
    /// their root's socket or their own deadline.
    pub(super) fn group_members_in_transition(&self) -> bool {
        self.groups
            .values()
            .flat_map(|group| &group.members)
            .any(|member| {
                !member_detached(member)
                    && !member.detach_overdue()
                    && !matches!(
                        member.stage,
                        MemberStage::Waiting | MemberStage::Active | MemberStage::Failed
                    )
            })
    }
    pub(super) fn audio_worker(&mut self, name: &str, request: u64) -> Option<&mut Worker> {
        if self
            .active
            .get(name)
            .is_some_and(|worker| worker.ticket.request == request)
        {
            return self.active.get_mut(name);
        }
        if self
            .candidates
            .get(name)
            .is_some_and(|worker| worker.ticket.request == request)
        {
            return self.candidates.get_mut(name);
        }
        self.groups
            .values_mut()
            .find(|group| group.owner.output == name && group.worker.ticket.request == request)
            .map(|group| &mut group.worker)
    }
    /// Records an audio failure for the generation in the running group slot.
    pub(super) fn fail_group_audio(&mut self, name: &str, reason: &str) -> Result<Option<bool>> {
        let Some(id) = controller_audio::group_id(name) else {
            return Ok(None);
        };
        self.fail_group_audio_in(id, output_owners::GroupSlot::Running, reason)
    }

    /// Records an audio failure for the candidate that took over the group.
    pub(super) fn fail_group_candidate_audio(
        &mut self,
        id: &str,
        request: u64,
        reason: &str,
    ) -> Result<Option<bool>> {
        if !self.group_candidates.get(id).is_some_and(|group| {
            group.worker.ticket.request == request && group.candidate_took_over()
        }) {
            return Ok(None);
        }
        self.fail_group_audio_in(id, output_owners::GroupSlot::Candidate, reason)
    }

    pub(super) fn group_candidate_audio_detached(&self, id: &str, request: u64) -> bool {
        self.group_candidates.get(id).is_some_and(|group| {
            group.worker.ticket.request == request && group.terminal.audio_detached
        })
    }

    /// Returns whether the selected group generation handled the fault. The
    /// caller retires the audio slot, which is out of `self.audio` during polling.
    fn fail_group_audio_in(
        &mut self,
        id: &str,
        slot: output_owners::GroupSlot,
        reason: &str,
    ) -> Result<Option<bool>> {
        use output_owners::GroupSlot;

        let groups = match slot {
            GroupSlot::Running => &self.groups,
            GroupSlot::Candidate => &self.group_candidates,
        };
        let Some(group) = groups.get(id) else {
            return Ok(None);
        };
        let retiring = !group.crashed
            && self.quiesce.is_none()
            && (group.stopping || group.members.iter().all(|member| member.stop_requested));
        if retiring {
            // The user stopped the group: its sound is being closed with it,
            // and the actor's socket may close before the controller's last
            // write (`Connection refused`). That is the retirement, not a
            // failure: no crash, no restart, no fault on the members; the
            // slot is released once its actor joins (decision `groups/sound-error-during-stop-not-failure`).
            eprintln!("manager shared group {id}: sound closed while the group stops ({reason})");
            return Ok(Some(true));
        }
        if self.detach_group_audio(id, slot, reason) {
            return Ok(Some(true));
        }
        let mut group = match slot {
            GroupSlot::Running => self.groups.remove(id),
            GroupSlot::Candidate => self.group_candidates.remove(id),
        }
        .expect("group found above");
        let failed = self.fail_group(
            &mut group,
            format!("group audio failed: {reason}"),
            Some(reason),
        );
        group.dirty = true;
        let crashed = group.crashed;
        let groups = match slot {
            GroupSlot::Running => &mut self.groups,
            GroupSlot::Candidate => &mut self.group_candidates,
        };
        groups.insert(id.to_owned(), group);
        failed?;
        self.persist(None, true)?;
        Ok(Some(crashed))
    }
    /// Lets the selected generation keep presenting on its local clock.
    /// The caller retires the audio actor. An unhealthy root or a failed
    /// detach command leaves the fault to the ordinary group failure path.
    fn detach_group_audio(
        &mut self,
        id: &str,
        slot: output_owners::GroupSlot,
        reason: &str,
    ) -> bool {
        use output_owners::GroupSlot;

        let groups = match slot {
            GroupSlot::Running => &mut self.groups,
            GroupSlot::Candidate => &mut self.group_candidates,
        };
        let Some(group) = groups.get_mut(id) else {
            return false;
        };
        let can_keep_presenting = group.worker.stage == Stage::Active || group.took_over();
        if group.crashed
            || group.stopping
            || group.error.is_some()
            || self.quiesce.is_some()
            || !can_keep_presenting
            || group.worker.failed_or_finished()
        {
            return false;
        }
        if let Err(error) = controller_audio::detach_root_audio(&mut group.worker, reason) {
            eprintln!("manager shared group {id}: sound detach failed: {error:#}");
            return false;
        }
        group.terminal.audio_detached = true;
        group.dirty = true;
        let health = self.group_audio.entry(id.to_owned()).or_default();
        health.audio_failures = health.audio_failures.saturating_add(1);
        let text = super::bounded_reason(reason);
        health.last_audio = Some(text.clone());
        health.silenced = Some((health.audio_failures, text));
        health.detached_at = Some(Instant::now());
        eprintln!(
            "manager shared group {id}: {AUDIO_DISABLED_CODE}: sound failed, the picture keeps running without sound: {reason}"
        );
        true
    }
    /// The one failure path of a group, whatever failed: its root process,
    /// the root's wire or its controller audio. A failure of a running group
    /// that nobody asked to stop is the group's own crash: recorded on the
    /// group and retried by bounded restart, not a manager-wide error
    /// (decision `groups/shared-process-failure-group-error`).
    /// `audio` is the sound's own diagnostic when the sound failed.
    fn fail_group(
        &mut self,
        group: &mut GroupWorker,
        reason: String,
        audio: Option<&str>,
    ) -> Result<()> {
        // Later polls can see the same unsuccessful exit while waiting for
        // scope extinction. Its disposition and member failures are decided
        // on the first crash, before the desired plan can change underneath it.
        if group.crashed {
            return Ok(());
        }
        let crashed_now = !group.stopping && self.quiesce.is_none();
        let was_active = group.worker.stage == Stage::Active;
        let compositor_lost = audio.is_none() && self.failed_for_the_display(&group.worker);
        // The cause on each output (decision `protocol/status-error-codes`).
        let code = if audio.is_some() {
            wlr_control::protocol::ProblemCode::AudioFailed
        } else if was_active {
            wlr_control::protocol::ProblemCode::ProcessExited
        } else {
            wlr_control::protocol::ProblemCode::ActivationFailed
        };
        // The root is stopped first: whatever fails below (the rollback's
        // `persist`), the failed root must not keep showing unsupervised.
        group
            .error
            .get_or_insert_with(|| crate::manager::problem(code.clone(), &reason));
        group.worker.error.get_or_insert_with(|| reason.clone());
        if self.recovery.shutdown_started() && group.stopping {
            // The shutdown already gave this root its IPC stop attempt.
            if let Err(error) = group.worker.owned.request_stop() {
                group
                    .worker
                    .stop_error
                    .get_or_insert_with(|| bounded(&error));
            }
        } else {
            let _ = group.stop();
        }
        let mut result = Ok(());
        let mut rolled_back = false;
        let mut blocked = false;
        let mut separated = self.separating.contains(&group.specification.id);
        if compositor_lost {
            group.crashed = true;
            if crashed_now {
                // No fault of the wallpaper or its sound: the bounded restart
                // shows the same assignment, first frame or not.
                self.group_audio
                    .entry(group.specification.id.clone())
                    .or_default()
                    .other_failure = true;
                self.recovery.failed_active(&group.worker);
            }
            if !self.recovery.retry_pending(&group.owner.output) {
                let outputs = self.generation_outputs(group);
                self.fail_outputs(
                    &outputs,
                    wlr_control::protocol::RejectedCode::ActivationFailed,
                    &reason,
                );
            }
        } else if crashed_now {
            group.crashed = true;
            let health = self
                .group_audio
                .entry(group.specification.id.clone())
                .or_default();
            match audio {
                Some(audio) => {
                    health.audio_failures = health.audio_failures.saturating_add(1);
                    health.last_audio = Some(super::bounded_reason(audio));
                }
                None => health.other_failure = true,
            }
            eprintln!(
                "manager shared group {}: failed: {reason}",
                group.specification.id
            );
            // An older generation cannot reject the newer change it was replacing.
            let outputs = self.generation_outputs(group);
            if separated {
                // Its outputs run separately (decision `shared/refusal-cache`).
                // The failed Shared generation itself is never restarted.
                self.recovery.failed_active(&group.worker);
            } else if was_active || (audio.is_some() && group.took_over()) {
                self.recovery.failed_active(&group.worker);
            } else if outputs.is_empty() {
                // Superseded before its first frame: it retires like a
                // crashed one and the owed launch starts what is saved.
                rolled_back = true;
                self.recovery.failed_active(&group.worker);
                if self.desired_edit().group(&group.specification.id).is_some() {
                    self.launches
                        .insert(Launch::Group(group.specification.id.clone()));
                }
            } else if let Some(refusal) = group.terminal.refused.clone() {
                // Content unfit for a Shared process: not a failure of the
                // assignment. The generation retires like a crashed one, the
                // outputs run separately (decision `shared/auto-topology`,
                // transition 7): no rollback, no `recovery_required`.
                separated = true;
                group.terminal.separated_after_refusal = true;
                self.recovery.failed_active(&group.worker);
                let members: Vec<String> = group
                    .members
                    .iter()
                    .map(|member| member.expected.address.output.clone())
                    .collect();
                let recipe = group.specification.members[0].clone();
                result = self.separate_refused_group(
                    &group.specification.id,
                    &members,
                    &recipe,
                    &refusal,
                );
            } else {
                match self.reject_outputs(
                    &outputs,
                    wlr_control::protocol::RejectedCode::ActivationFailed,
                    &reason,
                ) {
                    Ok(true) => {
                        // Failed before its first frame, and the previous assignment
                        // is saved again (decision `manager/rollback-before-first-frame`): the generation retires like
                        // a crashed one, then the owed launch starts the previous
                        // assignment. Nothing needs `recover`.
                        rolled_back = true;
                        self.recovery.failed_active(&group.worker);
                        self.launches
                            .insert(Launch::Group(group.specification.id.clone()));
                    }
                    Ok(false) => {
                        // Failed before its first frame (as an independent
                        // candidate): a restart would repeat it.
                        blocked = true;
                        self.recovery.block_group(&group.owner.output, &reason);
                        self.fail_outputs(
                            &outputs,
                            wlr_control::protocol::RejectedCode::ActivationFailed,
                            &reason,
                        );
                    }
                    Err(error) => {
                        // The rollback was not saved: the generation still
                        // retires (its scope closes, its root is stopped
                        // above) and waits for `recover`; the error is the
                        // caller's once the rest of the cleanup is done.
                        blocked = true;
                        self.recovery.failed_active(&group.worker);
                        self.recovery.block_group(&group.owner.output, &reason);
                        result = Err(error);
                    }
                }
            }
        }
        self.release_group_audio(&group.owner.output, group.worker.ticket.request);
        if !group.audio_started {
            self.recovery
                .abort_unsubmitted_audio(group.worker.ticket.request);
        }
        for member in &mut group.members {
            let name = &member.expected.address.output;
            if separated {
                self.owe_separated_output(name);
            }
            if member_detached(member) {
                continue;
            }
            if !member.stop_requested {
                member.stage = MemberStage::Failed;
                member.deadline = None;
                member.expected.current = None;
                member.expected.current_lane = None;
            }
            if self.other_process_shows(name) {
                self.state
                    .cancel_ticket(name, member.expected.address.ticket);
                continue;
            }
            if separated {
                // TRAIN: Release only the member's ticket. A transition-2
                // replacement can already hold the pending slot.
                result = crate::web::finish(
                    result,
                    self.state
                        .group_member_released(name, member.expected.address.ticket),
                );
                continue;
            }
            let marked = if compositor_lost {
                self.state
                    .cancel_ticket(name, member.expected.address.ticket);
                self.state.failed(name, code.clone(), &reason)
            } else if rolled_back {
                // The retirement is proven by the generation's scope
                // (`group_launch_ready`). A restored recovery requirement keeps
                // its own failure (decision `manager/rollback-before-first-frame`).
                self.state
                    .cancel_ticket(name, member.expected.address.ticket);
                self.record_member_failure(name, code.clone(), &reason)
            } else if blocked {
                // Another plan of the same wallpaper would repeat it: the
                // stop belongs to the output and outlives the process.
                Doubt::raise(
                    &mut member.doubt,
                    Doubt::new(code.clone(), &reason).needed_by(name),
                );
                self.state.candidate_cleanup_refused(
                    name,
                    member.expected.address.ticket,
                    code.clone(),
                    &reason,
                )
            } else if member
                .doubt
                .as_ref()
                .is_some_and(|doubt| doubt.problem.code == ProblemCode::CleanupUnconfirmed)
            {
                self.state.failed(name, code.clone(), &reason)
            } else {
                Doubt::raise(
                    &mut member.doubt,
                    Doubt::new(code.clone(), &reason).needed_by(name),
                );
                self.state
                    .cancel_ticket(name, member.expected.address.ticket);
                self.record_member_failure(name, code.clone(), &reason)
            };
            result = crate::web::finish(result, marked);
        }
        result
    }
    /// The last failure of `name` is that of its Shared process, unless a stop
    /// of the output's own launches names another.
    fn record_member_failure(&mut self, name: &str, code: ProblemCode, reason: &str) -> Result<()> {
        if self
            .state
            .outputs
            .get(name)
            .is_some_and(|output| output.recovery_required.is_some())
        {
            return Ok(());
        }
        self.state.failed(name, code, reason)
    }
    pub(super) fn spawn_group(&mut self, specification: GroupSpecification) -> Result<()> {
        let group = self.launch_generation(specification, None, false)?;
        self.groups.insert(group.specification.id.clone(), group);
        Ok(())
    }
    /// Launches a generation of `specification`: the group's generation, or
    /// a make-before-break `candidate` next to the running generation
    /// `replaces` (decision `shared/group-make-before-break`), or, without
    /// one, next to the processes its outputs show (a merge, transition 1 of
    /// decision `shared/auto-topology`). A candidate's member tickets are its
    /// own (`State::begin_candidate`) and its refusal leaves the running
    /// members' state alone.
    fn launch_generation(
        &mut self,
        specification: GroupSpecification,
        replaces: Option<u64>,
        candidate: bool,
    ) -> Result<GroupWorker> {
        let ticket = self.state.reserve_group_root()?;
        let generation = GroupGeneration::new(ticket.request)?;
        let mut members: Vec<GroupMember> = Vec::with_capacity(specification.members.len());
        for assignment in &specification.members {
            let begun = if candidate {
                self.state
                    .begin_candidate(assignment.clone(), Instant::now())
            } else {
                self.state.begin(assignment.clone(), Instant::now())
            };
            let member_ticket = match begun {
                Ok(member_ticket) => member_ticket,
                Err(error) if candidate => {
                    for member in &members {
                        let address = &member.expected.address;
                        self.state.cancel_candidate(&address.output, address.ticket);
                    }
                    return Err(error);
                }
                Err(error) => return Err(error),
            };
            members.push(GroupMember {
                expected: ExpectedMember {
                    address: MemberAddress {
                        group: generation,
                        output: assignment.output.clone(),
                        ticket: member_ticket,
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
            });
        }
        let member_names: Vec<_> = specification
            .members
            .iter()
            .map(|member| member.output.clone())
            .collect();
        let muted = self.group_muted(&specification.id);
        let mut owner = specification.members[0].clone();
        owner.output = format!("@shared:{}", specification.id);
        // One wallpaper per group (the recipe names its base project). A
        // muted launch hands the root the sound without volume, so it
        // neither hosts nor plays sound itself; the saved record stays.
        let saved_sound = self.wallpaper_audio_for(&specification.members[0]);
        let silent = muted.then(|| crate::config::WallpaperAudio {
            volume: 0,
            ..saved_sound.clone()
        });
        let sound = silent.as_ref().unwrap_or(&saved_sound);
        owner.fps = specification
            .members
            .iter()
            .map(|member| member.fps)
            .max()
            .context("group has no members")?;
        // Same owner form as the bootstrap: members keep their own modes.
        owner.fps_mode = wlr_platform::FpsMode::Cap;
        let register = |server: &mut Self| {
            if replaces.is_some() {
                server.recovery.register_group_candidate(&owner, ticket)
            } else {
                server.recovery.register_group(&owner, ticket)
            }
        };
        #[cfg(not(all(test, target_os = "linux")))]
        let registered = register(self);
        #[cfg(all(test, target_os = "linux"))]
        let test_root = transitions::seam::take_group_root(&owner.output);
        #[cfg(all(test, target_os = "linux"))]
        let registered = match &test_root {
            Some(root) if replaces.is_some() => {
                self.recovery
                    .test_launch_group_candidate(&owner, ticket, &root.scopes)
            }
            Some(root) => {
                self.recovery
                    .test_hold_removable_group_root(&owner, ticket, &root.scopes)
            }
            None => register(self),
        };
        if let Err(error) = registered {
            if candidate {
                for member in &members {
                    let address = &member.expected.address;
                    self.state.cancel_candidate(&address.output, address.ticket);
                }
                return Err(error);
            }
            for name in &member_names {
                self.state.cancel(name);
                self.state.failed(
                    name,
                    wlr_control::protocol::ProblemCode::LaunchFailed,
                    &bounded(&error),
                )?;
            }
            self.persist(None, self.runtime_active())?;
            return Err(error);
        }
        let members_addresses: Vec<MemberAddress> = members
            .iter()
            .map(|member| member.expected.address.clone())
            .collect();
        let result = (|| -> Result<_> {
            #[cfg(all(test, target_os = "linux"))]
            if let Some(transitions::seam::TestGroupRoot {
                mut worker,
                hello_deadline,
                ..
            }) = test_root
            {
                let token = transitions::seam::TEST_GROUP_TOKEN;
                if let Some(deadline) = hello_deadline
                    && let Err(error) = receive_worker_hello(
                        &mut worker.stream,
                        std::process::id(),
                        token,
                        deadline,
                    )
                    .and_then(|()| worker.stream.set_nonblocking(true).map_err(Into::into))
                {
                    self.recovery.retain_failed_root(ticket, worker.owned);
                    return Err(WorkerHandshakeFailure::new(error, deadline).into());
                }
                worker.ticket = ticket;
                worker.sequence = 0;
                worker.stage = Stage::Launched;
                return Ok((worker, None, token.into(), None));
            }
            let mut entropy = [0; 16];
            File::open("/dev/urandom")?.read_exact(&mut entropy)?;
            let token: String = entropy.iter().map(|byte| format!("{byte:02x}")).collect();
            let (clock, receiver) = if specification.hosted_audio(sound)? {
                self.recovery
                    .bind_audio(&owner.output, ticket.request, ticket.request);
                let (clock, receiver) = crate::managed_audio::ipc::Writer::pair(
                    crate::managed_audio::ipc::Identity::new(ticket.request, &token)?,
                )?;
                (Some(clock), Some(receiver))
            } else {
                (None, None)
            };
            // The root gets only its own group: other groups and independent
            // assignments are not its business.
            let shared = self
                .shared_desired
                .as_ref()
                .context("shared desired missing")?
                .group_only(&specification.id)?;
            let configured = shared.assignments().len();
            let config = shared.encode()?;
            let member_tickets:Vec<_>=members.iter().map(|member|json!({"output":member.expected.address.output,"request":member.expected.address.ticket.request,"connection":member.expected.address.ticket.connection})).collect();
            let message = json!({"config":serde_json::from_slice::<Value>(&config)?,"audio":sound.value(),"shared_group":specification.id,"members":member_tickets,"request":ticket.request,"connection":ticket.connection,"controller_audio":clock.is_some(),"analysis_held":candidate,"recovered_subset":specification.members.len() < configured,"audio_endpoint":clock.is_some().then_some(&token)});
            let (worker, _) = self.launch_worker(
                &owner,
                ticket,
                &token,
                message,
                receiver,
                super::owned_scope::LaunchSource::Exec,
            )?;
            let fit =
                candidate.then(|| super::group_fit::FitMonitor::new(self.memory_roots.clone()));
            Ok((worker, clock, token, fit))
        })();
        match result {
            Ok((mut worker, clock, token, fit)) => {
                worker.launched.sound = saved_sound;
                worker.launched.silent = silent.is_some();
                Ok(GroupWorker {
                    specification,
                    owner,
                    worker,
                    members,
                    profile: false,
                    clock,
                    endpoint: token,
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
                    candidate_phase: candidate.then(|| CandidatePhase::Preparing {
                        deadline: Instant::now() + CANDIDATE_PREPARE_DEADLINE,
                    }),
                    replaces,
                    fit,
                })
            }
            Err(error) => {
                self.recovery
                    .close(ticket, &bounded(&error), Instant::now());
                self.recovery.abort_unsubmitted_audio(ticket.request);
                if candidate {
                    for member in &members_addresses {
                        self.state.cancel_candidate(&member.output, member.ticket);
                    }
                    return Err(error);
                }
                for name in member_names {
                    self.state.cleanup_refused(
                        &name,
                        wlr_control::protocol::ProblemCode::LaunchFailed,
                        &bounded(&error),
                    )?;
                }
                self.persist(None, true)?;
                Err(error)
            }
        }
    }
    /// The generation of `key` is gone; `reason` is what its process
    /// reported. It replaces what the manager saw of that end.
    pub(super) fn group_scope_failure(&mut self, key: &str, reason: Option<&str>) -> Result<()> {
        // The candidate owns the restart episode once it took over. Its
        // predecessor can still be in the running slot while it withdraws.
        if let Some(group) = self
            .group_candidates
            .values_mut()
            .filter(|group| group.crashed && group.candidate_took_over())
            .chain(self.groups.values_mut())
            .find(|group| group.owner.output == key)
        {
            if group.terminal.separated_after_refusal {
                return Ok(());
            }
            let first = group.error.get_or_insert_with(|| {
                crate::manager::problem(
                    wlr_control::protocol::ProblemCode::ProcessExited,
                    reason.unwrap_or(super::owned_scope::UNREPORTED_END),
                )
            });
            let code = first.code.clone();
            let first = first.message.clone().unwrap_or_default();
            let names: Vec<_> = group
                .members
                .iter()
                .filter(|member| !member_detached(member))
                .map(|member| member.expected.address.output.clone())
                .collect();
            for name in names {
                self.record_member_failure(&name, code.clone(), reason.unwrap_or(&first))?;
            }
        } else if let Some(shared) = &self.shared_desired {
            for specification in shared.specifications() {
                if format!("@shared:{}", specification.id) != key {
                    continue;
                }
                for member in specification.members {
                    // The process that ended never showed this output. What
                    // shows it keeps its frame, monitor and state (decision
                    // `shared/no-candidate-without-output`).
                    if self.other_process_shows(&member.output) {
                        continue;
                    }
                    self.state.failed(
                        &member.output,
                        wlr_control::protocol::ProblemCode::ProcessExited,
                        reason.unwrap_or(super::owned_scope::UNREPORTED_END),
                    )?;
                    self.state.cancel(&member.output);
                    self.state.group_member_unbound(&member.output)?;
                    self.state.recovered(&member.output)?;
                }
            }
        }
        Ok(())
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn stop_group_roots(&mut self) -> Result<()> {
        let signalled = self.signal_group_roots();
        crate::web::finish(
            signalled,
            self.poll_group_stop_commands(&mut BTreeMap::new(), Instant::now(), None),
        )
    }

    pub(super) fn signal_group_roots(&mut self) -> Result<()> {
        let mut result = Ok(());
        let signal_shutdown = self.recovery.signal_shutdown();
        for group in self
            .groups
            .values_mut()
            .chain(self.group_candidates.values_mut())
        {
            let signal = if group.stopping || group.crashed || group.worker.closed {
                group.stopping = true;
                group.worker.owned.request_stop()
            } else {
                group.request_stop()
            };
            if let Err(error) = &signal {
                group
                    .worker
                    .stop_error
                    .get_or_insert_with(|| bounded(error));
            }
            if !signal_shutdown {
                result = crate::web::finish(result, signal);
            }
        }
        result
    }

    pub(super) fn poll_group_stop_commands(
        &mut self,
        pending: &mut BTreeMap<u64, Vec<u8>>,
        deadline: Instant,
        urgent: Option<&wlr_platform::StopToken>,
    ) -> Result<()> {
        let mut result = Ok(());
        let signal_shutdown = self.recovery.signal_shutdown();
        for group in self
            .groups
            .values_mut()
            .chain(self.group_candidates.values_mut())
        {
            if urgent.is_some_and(wlr_platform::StopToken::is_stopped) {
                break;
            }
            let request = group.worker.ticket.request;
            let delivered = Self::poll_group_stop_command(group, pending, deadline);
            if matches!(delivered, Ok(false)) {
                continue;
            }
            pending.remove(&request);
            if let Err(error) = &delivered {
                group
                    .worker
                    .stop_error
                    .get_or_insert_with(|| bounded(error));
            }
            if !signal_shutdown {
                result = crate::web::finish(result, delivered.map(drop));
            }
        }
        result
    }

    /// Attempts the shutdown frame once, leaving its unwritten suffix for the
    /// next grace-loop pass. Other roots can receive their stop in this pass.
    fn poll_group_stop_command(
        group: &mut GroupWorker,
        pending: &mut BTreeMap<u64, Vec<u8>>,
        deadline: Instant,
    ) -> Result<bool> {
        use rustix::{io::Errno, net};

        if group.crashed || group.worker.closed || group.worker.exit.is_some() {
            group.stop_command_pending = false;
            return Ok(true);
        }
        let worker = &group.worker;
        let request = worker.ticket.request;
        if std::mem::take(&mut group.stop_command_pending) {
            let message = json!({"command":"stop","sequence":worker.sequence,"confirmation":1});
            pending.insert(request, encode_frame(&message, MAX_BYTES)?);
        }
        let Some(bytes) = pending.get_mut(&request) else {
            return Ok(true);
        };
        let sent = net::send(&worker.stream, bytes, crate::control_transport::SEND_NOW);
        #[cfg(all(test, target_os = "linux"))]
        if sent == Err(Errno::AGAIN) {
            runtime_tests::observe_root_stop_write(worker);
        }
        match sent {
            Ok(0) => bail!("manager peer closed during write"),
            Ok(count) if count == bytes.len() => return Ok(true),
            Ok(count) => drop(bytes.drain(..count)),
            Err(Errno::PIPE | Errno::CONNRESET) => return Ok(true),
            Err(Errno::AGAIN | Errno::INTR) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        ensure!(Instant::now() < deadline, "manager write deadline elapsed");
        Ok(false)
    }

    fn observe_group_shutdown(&mut self, group: &mut GroupWorker) -> Result<()> {
        if let Err(error) = self.group_events(group) {
            group.worker.error.get_or_insert_with(|| bounded(&error));
        }
        if !group.audio_started {
            self.recovery
                .abort_unsubmitted_audio(group.worker.ticket.request);
        }
        if group.terminal.scope.is_none()
            && let Some(reason) = group.worker.shutdown_failure()
        {
            let reason = if group.worker.error.is_some() {
                "group root failed"
            } else {
                reason
            };
            let diagnostic = group.worker.retirement_diagnostic(reason);
            self.record_group_shutdown_failure(group, &diagnostic)?;
        }
        Ok(())
    }

    fn signal_group_retired(&self, group: &GroupWorker) -> bool {
        let request = group.worker.ticket.request;
        group.worker.exit.is_some()
            && !self.recovery.has_generation(request)
            && !self.generation_audio_held(&group.owner.output, request)
    }

    fn record_group_shutdown(&mut self, group: &mut GroupWorker) -> Result<()> {
        let cleanup_confirmed = group.terminal.scope.is_some() && group.source_confirmed();
        if cleanup_confirmed {
            return Ok(());
        }
        self.recovery.mark_shutdown_unclean();
        if group.worker.shutdown_failure().is_some() {
            return Ok(());
        }
        self.record_group_shutdown_failure(
            group,
            "group retired without confirmed source or scope cleanup",
        )
    }

    fn record_group_shutdown_failure(
        &mut self,
        group: &mut GroupWorker,
        diagnostic: &str,
    ) -> Result<()> {
        let code = group
            .error
            .as_ref()
            .map_or(wlr_control::protocol::ProblemCode::ProcessExited, |error| {
                error.code.clone()
            });
        group.error = Some(crate::manager::problem(code.clone(), diagnostic));
        for member in &group.members {
            let address = &member.expected.address;
            if !member_detached(member) && self.state.outputs.contains_key(&address.output) {
                self.record_member_failure(&address.output, code.clone(), diagnostic)?;
            }
        }
        Ok(())
    }

    pub(super) fn poll_groups(&mut self) -> Result<()> {
        // Make-before-break candidates next to running generations (decision
        // `shared/group-make-before-break`): first, so a candidate that
        // presented retires the running members in this same poll.
        let mut result = self.poll_group_candidates();
        let ids: Vec<_> = self.groups.keys().cloned().collect();
        for id in ids {
            let Some(mut group) = self.groups.remove(&id) else {
                continue;
            };
            let signal_shutdown = self.recovery.signal_shutdown();
            // A root on its way out has been replaced or stopped: how it ends is
            // its own history and no error of the manager, which would refuse
            // commands about the outputs others show (decision
            // `shared/one-judge-of-a-withdrawal`).
            let leaving = transitions::group_retiring(&group);
            let mut polled = if signal_shutdown {
                self.observe_group_shutdown(&mut group)
            } else {
                self.advance_group(&mut group)
            };
            if !signal_shutdown
                && polled.is_ok()
                && group.worker.exit.is_some_and(|exit| !exit.success())
            {
                polled = Err(anyhow::anyhow!(
                    "group root exited with primary failure after retirement: {}",
                    group.worker.retirement_diagnostic("group root exit")
                ));
            }
            let request = group.worker.ticket.request;
            if let Err(error) = &polled
                && !signal_shutdown
            {
                let reason = bounded(error);
                if leaving && group.error.is_none() {
                    eprintln!(
                        "manager shared group {id}: the leaving process ended badly: {reason}"
                    );
                }
                // Collected, not returned here: the group goes back to its
                // map below (or retires) and stays supervised.
                result = crate::web::finish(result, self.fail_group(&mut group, reason, None));
            }
            self.recovery.note(&group.worker);
            let crashed = group.crashed;
            // By generation, not by the group's key: a make-before-break
            // candidate holds the key, its scope and the group's sound while
            // the generation it replaces retires (decision
            // `shared/group-candidate-generation-scope`).
            let key = &group.owner.output;
            let audio_held = self.generation_audio_held(key, request);
            let held = self.recovery.has_generation(request);
            let complete = group.source_confirmed()
                && group.worker.clean == Some(true)
                && group.worker.exit.is_some()
                && !audio_held
                && !held;
            let extinct = group.worker.exit.is_some()
                && !audio_held
                && !held
                && ((self.recovery.restart_ready_generation(key, request)
                    && self.recovery.last_failure(key).is_some())
                    || self.recovery.generation_history(request).is_some());
            let signal_retired =
                signal_shutdown && group.worker.exit.is_some() && !audio_held && !held;
            if signal_retired {
                result = crate::web::finish(result, self.record_group_shutdown(&mut group));
            }
            if complete || extinct || signal_retired {
                self.release_group_removals(&group);
                let completion = if group
                    .terminal
                    .scope
                    .as_ref()
                    .is_some_and(|receipt| receipt["kind"] == "scope-extinct")
                {
                    Completion::ScopeExtinction
                } else if complete {
                    Completion::CleanRetirement
                } else {
                    Completion::ScopeExtinction
                };
                self.retain_group_terminal(&group, completion);
                let separated = self.separating.remove(&id);
                for member in &group.members {
                    let name = &member.expected.address.output;
                    if separated {
                        self.owe_separated_output(name);
                    }
                    if member_detached(member) {
                        continue;
                    }
                    let ticket = member.expected.address.ticket;
                    // After a topology split, retirement releases the old
                    // member. The independent output still needs `recover`.
                    let awaiting_separate_recovery = self.desired.contains_key(name)
                        && self.desired_group_of(name).is_none()
                        && self.output_requires_recovery(name);
                    if self.output_held_by_group(name) || self.output_held_independently(name) {
                        self.state.cancel_ticket(name, ticket);
                    } else if separated || awaiting_separate_recovery {
                        self.state.group_member_released(name, ticket)?;
                    } else {
                        self.state.finish_group_member_retirement(name, ticket)?;
                    }
                }
                if self.quiesce.is_none()
                    || polled.is_err()
                    || !matches!(completion, Completion::CleanRetirement)
                {
                    self.persist(None, self.runtime_active())?;
                }
            } else {
                let dirty = std::mem::take(&mut group.dirty);
                self.groups.insert(id, group);
                if polled.is_err() || (dirty && self.quiesce.is_none()) {
                    self.persist(None, true)?;
                }
            }
            if !crashed && !leaving {
                result = crate::web::finish(result, polled);
            }
        }
        result
    }
    /// The group of `key` runs: its root is Active and nothing failed.
    pub(super) fn group_running(&self, key: &str) -> bool {
        self.groups.values().any(|group| {
            group.owner.output == key
                && group.worker.stage == Stage::Active
                && !group.stopping
                && !group.crashed
                && group.error.is_none()
        })
    }
    /// Bounded automatic restart of a crashed Shared group (decision `groups/shared-process-failure-group-error`):
    /// after its backoff, only once every previous process, scope and audio
    /// owner is retired, and only for the members the user still has enabled.
    pub(super) fn restart_groups(&mut self, now: Instant) -> Result<()> {
        let specifications = self
            .shared_desired
            .as_ref()
            .map(|shared| shared.specifications())
            .unwrap_or_default();
        for specification in specifications {
            let key = format!("@shared:{}", specification.id);
            let enabled: BTreeSet<String> = specification
                .members
                .iter()
                .map(|member| member.output.clone())
                .filter(|name| self.enabled.contains(name))
                .collect();
            let id = specification.id.clone();
            if self.launches.contains(&Launch::Group(id.clone())) {
                // A launch the user asked for owns the next generation.
                continue;
            }
            // Only this group's outputs, process, scope and audio must be
            // free: other groups and independent outputs keep running.
            let gated = !self.group_launch_ready(&id, &specification.members);
            if self.audio_fallback_due(&id, &key) && !enabled.is_empty() {
                // Every failure of the exhausted episode was the sound's: one
                // launch without sound instead of an empty desktop.
                if gated || !self.recovery.restart_without_audio(&key) {
                    continue;
                }
                let health = self.group_audio.entry(id.clone()).or_default();
                let reason = health.last_audio.take().unwrap_or_default();
                eprintln!(
                    "manager shared group {id}: sound failed {} times; running without sound: {reason}",
                    health.audio_failures
                );
                *health = GroupAudioHealth {
                    silenced: Some((health.audio_failures, reason)),
                    ..GroupAudioHealth::default()
                };
            } else if !self.recovery.retry_due(&key, now, !enabled.is_empty())
                || gated
                || !self.recovery.consume_retry(&key, now, true)
            {
                continue;
            }
            for member in &specification.members {
                self.state.recovered(&member.output)?;
            }
            let specification = if enabled.len() < specification.members.len() {
                project_enabled_specification(specification, &enabled)?
            } else {
                specification
            };
            // Runtime marker before any child, as for an accepted Start.
            self.persist(None, true)?;
            eprintln!(
                "manager shared group {}: automatic restart",
                specification.id
            );
            if let Err(error) = self.spawn_group(specification) {
                // Launch/admission failures repeat for the same input.
                let reason = bounded(&error);
                self.recovery.block(&key, &reason);
                self.fail_transaction(
                    &super::rejection::Subject::Group(id),
                    wlr_control::protocol::RejectedCode::ActivationFailed,
                    &reason,
                );
            }
        }
        Ok(())
    }
    /// The restart of group `id` stopped at its limit, every failure of the
    /// episode was its sound, and it has not run without sound yet.
    fn audio_fallback_due(&self, id: &str, key: &str) -> bool {
        self.recovery.exhausted(key)
            && self.group_audio.get(id).is_some_and(|health| {
                health.audio_failures > 0 && !health.other_failure && health.silenced.is_none()
            })
    }
    /// The group `id` is launched without sound (decision `groups/exhausted-sound-failures-start-silent`).
    pub(super) fn group_muted(&self, id: &str) -> bool {
        self.group_audio
            .get(id)
            .is_some_and(|health| health.silenced.is_some())
    }
    /// Status warning of a running group without sound: its error and
    /// a `restart` record with the same audio problem code.
    pub(super) fn group_audio_warning(
        &self,
        id: &str,
    ) -> Option<(
        wlr_control::protocol::Problem,
        Option<wlr_control::protocol::ProcessRestart>,
    )> {
        use crate::manager::bounded_problem;
        use wlr_control::protocol::ProblemCode;
        let health = self.group_audio.get(id)?;
        let (failures, reason) = health.silenced.as_ref()?;
        let project = self
            .shared_desired
            .as_ref()?
            .specifications()
            .into_iter()
            .find(|specification| specification.id == id)?
            .members
            .first()?
            .project
            .display()
            .to_string();
        if health.detached_at.is_some() {
            // Silenced in place (decision `groups/sound-failure-keeps-picture`): nothing was restarted.
            let error = bounded_problem(
                ProblemCode::AudioDisabledAfterFailures,
                &format!(
                    "the sound of project {project} failed, the picture keeps running without sound; last sound failure: {reason}; apply, start, recover, another wallpaper or a volume change turns the sound back on"
                ),
            );
            return Some((error, None));
        }
        let error = bounded_problem(
            ProblemCode::AudioDisabledAfterFailures,
            &format!(
                "the sound of project {project} failed {failures} times in a row, the group runs without sound; last sound failure: {reason}; apply, start, another wallpaper or a volume change turns the sound back on"
            ),
        );
        let (limit, window_failures, window_limit) =
            self.recovery.restart_limits(&format!("@shared:{id}"));
        let restart = wlr_control::protocol::ProcessRestart {
            state: wlr_control::protocol::RestartState::Restarted,
            project,
            failures: *failures,
            limit,
            window_failures,
            window_limit,
            retry_delay_ms: None,
            reason: Some(bounded_problem(
                ProblemCode::AudioDisabledAfterFailures,
                &format!("{failures} sound failures; last: {reason}"),
            )),
        };
        Some((error, Some(restart)))
    }
    /// Health of the sound hosted for `key` (`@shared:<id>` with `group`, or
    /// an independent output): `disabled` while a group runs without sound,
    /// `degraded` while the actor reports a degradation, `ok` while a slot
    /// plays; `None` without hosted sound (decision `groups/status-audio-health-field`).
    pub(super) fn audio_status(
        &self,
        key: &str,
        group: Option<&str>,
    ) -> Option<wlr_control::protocol::SoundStatus> {
        use wlr_control::protocol::{AudioState, SoundStatus};
        let now = Instant::now();
        let millis = |since: Instant| {
            u64::try_from(now.saturating_duration_since(since).as_millis()).unwrap_or(u64::MAX)
        };
        let disabled = |reason: &str, since: Option<Instant>, failures: u32| SoundStatus {
            state: AudioState::Disabled,
            reason: Some(format!("{AUDIO_DISABLED_CODE}: {reason}")),
            since_ms: since.map(millis),
            attempts: Some(failures),
            mute_reason: None,
        };
        if let Some(health) = group.and_then(|id| self.group_audio.get(id))
            && let Some((failures, reason)) = &health.silenced
        {
            return Some(disabled(reason, health.detached_at, *failures));
        }
        // An independent output whose sound was detached in place (decision
        // `audio/independent-sound-failure-keeps-picture`): its released slot is no longer the truth.
        if group.is_none()
            && let Some(detached) = self
                .active
                .get(key)
                .and_then(|worker| worker.audio_detached.as_ref())
        {
            return Some(disabled(&detached.reason, Some(detached.since), 1));
        }
        let slot = self.audio.get(key)?;
        Some(match slot.degraded() {
            Some(degraded) => SoundStatus {
                state: AudioState::Degraded,
                reason: Some(degraded.reason.to_owned()),
                since_ms: Some(millis(degraded.since)),
                attempts: Some(degraded.attempts),
                mute_reason: None,
            },
            None => SoundStatus {
                state: AudioState::Ok,
                reason: None,
                since_ms: None,
                attempts: None,
                mute_reason: None,
            },
        })
    }
    /// [`Self::audio_status`] of the running group `id`.
    pub(super) fn group_audio_status(
        &self,
        id: &str,
    ) -> Option<wlr_control::protocol::SoundStatus> {
        let group = self
            .groups
            .get(id)
            .filter(|group| !group.stopping && group.error.is_none())?;
        self.audio_status(&group.owner.output, Some(id))
    }

    /// Sound analysis state of the running group `id`.
    pub(super) fn group_analysis_status(
        &self,
        id: &str,
    ) -> Option<wlr_control::protocol::AnalysisState> {
        let group = self
            .groups
            .get(id)
            .filter(|group| !group.stopping && group.error.is_none())?;
        group_analysis(group, &self.wallpaper_audio_for(&group.owner))
    }
    /// Presented-frame spacing the root of a Shared group reported last for
    /// its member on output `name` (the status `applied_interval_ms`).
    pub(super) fn group_member_interval(&self, name: &str) -> Option<Duration> {
        self.groups
            .values()
            .flat_map(|group| &group.members)
            .filter(|member| member.expected.address.output == name)
            .find_map(|member| member.applied_interval)
    }
    /// Frame rate the root of a Shared group measured last on its member on
    /// output `name` (the status `frames`): this output's, not the group's.
    pub(super) fn group_member_frame_stats(&self, name: &str) -> Option<wlr_platform::FrameStats> {
        self.groups
            .values()
            .flat_map(|group| &group.members)
            .filter(|member| member.expected.address.output == name)
            .find_map(|member| member.frame_stats)
    }
    /// Playback rate the running Shared group `id` plays at now: its hosted
    /// sound's audible rate, else the rate the group root reports for its
    /// own clock (status `applied_playback_rate`).
    pub(super) fn group_playback_rate(
        &self,
        id: &str,
    ) -> Option<wlr_control::protocol::PlaybackRate> {
        let group = self
            .groups
            .get(id)
            .filter(|group| !group.stopping && group.error.is_none())?;
        match self.audio.get(&group.owner.output) {
            Some(slot) => slot.applied_playback_rate(),
            None => group.worker.applied_rate,
        }
    }
    /// Playback rate output `name` shows now: its running group's, else its
    /// hosted sound's audible rate, else its worker's own clock.
    pub(super) fn output_playback_rate(
        &self,
        name: &str,
    ) -> Option<wlr_control::protocol::PlaybackRate> {
        if let Some((id, _)) = self.groups.iter().find(|(_, group)| {
            group
                .members
                .iter()
                .any(|member| member.expected.address.output == name && !member_detached(member))
        }) {
            return self.group_playback_rate(id);
        }
        if let Some(slot) = self.audio.get(name) {
            return slot.applied_playback_rate();
        }
        self.active
            .get(name)
            .or_else(|| self.candidates.get(name))
            .and_then(|worker| worker.applied_rate)
    }
    /// The running group that shows output `name`.
    fn running_group_of(&self, name: &str) -> Option<(&String, &GroupWorker)> {
        self.groups.iter().find(|(_, group)| {
            group
                .members
                .iter()
                .any(|member| member.expected.address.output == name && !member_detached(member))
        })
    }

    /// Sound analysis of output `name` (or its running group). Each display
    /// process captures for itself, so the state is the output's; playback
    /// is the wallpaper's (`status.wallpapers[].sound`, decision
    /// `audio/sound-belongs-to-wallpaper`).
    pub(super) fn output_audio_status(
        &self,
        name: &str,
    ) -> Option<wlr_control::protocol::AudioStatus> {
        let analysis = match self.running_group_of(name) {
            Some((id, _)) => self.group_analysis_status(id),
            None => self.output_analysis(name),
        };
        analysis.map(wlr_control::protocol::AudioStatus::analysis)
    }

    /// The web page output `name` (or its running group) shows, when there is something
    /// to tell of it.
    pub(super) fn output_page_status(
        &self,
        name: &str,
    ) -> Option<wlr_control::protocol::PageStatus> {
        let worker = match self.running_group_of(name) {
            Some((_, group)) => (!group.stopping && group.error.is_none()).then_some(&group.worker),
            None => self.active.get(name).or_else(|| self.candidates.get(name)),
        };
        worker
            .filter(|worker| !worker.failed_or_finished())
            .map(|worker| &worker.page)
            .filter(|page| **page != wlr_control::protocol::PageStatus::default())
            .cloned()
    }

    /// Hosted playback health of the sound output `name` plays (or its
    /// running group plays), with the automatic mute reason. A process that
    /// plays its own audible sound (Video, Web) reports `ok` while desktop
    /// policy mutes it; otherwise `None` without hosted sound.
    pub(super) fn output_sound_status(
        &self,
        name: &str,
    ) -> Option<wlr_control::protocol::SoundStatus> {
        use wlr_control::protocol::{AudioMuteReason, AudioState, SoundStatus};

        let actor_audible = |key: &str| {
            self.audio
                .get(key)
                .is_some_and(controller_audio::Slot::serves_audible_playback)
        };
        let (sound, audible) = match self.running_group_of(name) {
            Some((id, group)) => (
                self.group_audio_status(id),
                group.holds_audible_playback() || actor_audible(group.owner.output.as_str()),
            ),
            None => (
                self.audio_status(name, None),
                self.active
                    .get(name)
                    .is_some_and(Worker::holds_audible_playback)
                    || actor_audible(name),
            ),
        };
        let mute_reason =
            (self.desktop.muted() && audible).then_some(AudioMuteReason::MutedByOtherApp);
        match sound {
            Some(mut sound) => {
                sound.mute_reason = mute_reason;
                Some(sound)
            }
            None => mute_reason.map(|reason| SoundStatus {
                state: AudioState::Ok,
                reason: None,
                since_ms: None,
                attempts: None,
                mute_reason: Some(reason),
            }),
        }
    }
    fn advance_group(&mut self, group: &mut GroupWorker) -> Result<()> {
        self.group_events(group)?;
        ensure!(
            !group.worker.compositor_lost,
            "{}",
            group
                .worker
                .retirement_diagnostic("Wayland compositor lost")
        );
        self.advance_running_group(group)
    }

    pub(super) fn track_shared_removal(
        &mut self,
        revision: u64,
        outputs: &BTreeSet<String>,
        mut failures: OutputFailures,
    ) {
        // Topology changes can already have sent the member stop by this point.
        for member in self
            .groups
            .values()
            .chain(self.group_candidates.values())
            .flat_map(|group| &group.members)
            .filter(|member| member.stage == MemberStage::Detaching)
        {
            let address = &member.expected.address;
            if outputs.contains(&address.output) {
                // Member tickets use the same request allocator as worker generations.
                failures
                    .workers
                    .entry(address.output.clone())
                    .or_default()
                    .insert(address.ticket.request);
            }
        }
        self.track_removal(revision, failures);
    }

    /// Scope retirement releases any member tickets still held by this root.
    fn release_group_removals(&mut self, group: &GroupWorker) {
        for member in &group.members {
            let address = &member.expected.address;
            self.complete_removal_worker(address.ticket.request, None);
        }
    }

    /// Drains the root's events of any generation, running or candidate
    /// (decision `shared/group-make-before-break`): a candidate's member
    /// tickets are its own (`State::begin_candidate`), its sound waits for
    /// the handoff.
    fn group_events(&mut self, group: &mut GroupWorker) -> Result<()> {
        let events = group.worker.event_batch();
        let reap_after_read_error =
            self.recovery.shutdown_started() && events.iter().any(Result::is_err);
        let result = apply_worker_event_batch(
            events,
            |event| {
                is_worker_retirement_observation(event)
                    || matches!(
                        event["event"].as_str(),
                        Some("shared-source-retired" | "shared-member-unbound-cancelled")
                    )
                    || (event["event"] == "shared-member" && event["message"]["kind"] == "detached")
            },
            |event, phase| self.group_event(group, event, phase),
        );
        if result.is_err() {
            group.dirty = true;
            group.terminal.source_receipt_required = true;
        }
        // The observation error remains primary even if the reap attempt fails.
        if reap_after_read_error && let Ok(exit) = group.worker.owned.try_wait() {
            group.worker.exit = exit;
        }
        result
    }

    /// Doubts about the members that still hold their outputs.
    pub(super) fn member_doubts(&self) -> impl Iterator<Item = &Doubt> {
        self.groups
            .values()
            .chain(self.group_candidates.values())
            .flat_map(|group| &group.members)
            .filter(|member| !member_detached(member))
            .filter_map(|member| member.doubt.as_ref())
    }

    /// [`Self::member_doubts`] with the output of each member.
    pub(super) fn member_doubts_mut(&mut self) -> impl Iterator<Item = (&str, &mut Doubt)> {
        self.groups
            .values_mut()
            .chain(self.group_candidates.values_mut())
            .flat_map(|group| &mut group.members)
            .filter_map(|member| {
                let output = member.expected.address.output.as_str();
                Some((output, member.doubt.as_mut()?))
            })
    }

    /// Where the doubt about the member on `output` of root `root` is kept.
    pub(super) fn member_doubt_slot(
        &mut self,
        output: &str,
        root: u64,
    ) -> Option<&mut Option<Doubt>> {
        self.groups
            .values_mut()
            .chain(self.group_candidates.values_mut())
            .filter(|group| group.worker.ticket.request == root)
            .flat_map(|group| &mut group.members)
            .find(|member| member.expected.address.output == output && !member_detached(member))
            .map(|member| &mut member.doubt)
    }

    /// The outputs whose member is past its detach deadline under a root that
    /// goes on; a retiring root has its own deadline.
    pub(super) fn overdue_members(&self) -> impl Iterator<Item = &str> {
        self.groups
            .values()
            .chain(self.group_candidates.values())
            .filter(|group| !transitions::group_retiring(group))
            .flat_map(|group| &group.members)
            .filter(|member| member.detach_overdue())
            .map(|member| member.expected.address.output.as_str())
    }

    /// The outputs among `waiting` whose wait for such a member ran out.
    pub(super) fn expire_member_waits(
        &mut self,
        waiting: &BTreeSet<String>,
        now: Instant,
    ) -> Vec<(String, String)> {
        self.groups
            .values_mut()
            .chain(self.group_candidates.values_mut())
            .filter(|group| !transitions::group_retiring(group))
            .flat_map(|group| &mut group.members)
            .filter(|member| member.detach_overdue())
            .filter_map(|member| {
                let output = &member.expected.address.output;
                let doubt = member.doubt.as_mut()?;
                doubt
                    .wait_ran_out(output, waiting.contains(output), now)
                    .then(|| (output.clone(), MEMBER_DETACH_TIMEOUT.to_owned()))
            })
            .collect()
    }

    /// Called while the retiring generation is out of the group maps.
    fn other_process_shows(&self, output: &str) -> bool {
        self.owners(output).showing.is_some()
    }

    /// The process that shows `name` lost its output. A member of a preparing
    /// group that never had the output cannot report that itself: its ticket
    /// waits for the output from here on.
    pub(super) fn output_lost(&mut self, name: &str) -> Result<()> {
        self.state.shown_connection(name, false);
        let unbound = self
            .group_candidates
            .values()
            .flat_map(|candidate| &candidate.members)
            .find(|member| {
                member.expected.address.output == name
                    && member.stage == MemberStage::Waiting
                    && !member.stop_requested
            })
            .map(|member| member.expected.address.ticket);
        match unbound {
            Some(ticket) => self.state.candidate_unbound(name, ticket),
            None => Ok(()),
        }
    }

    fn release_member_binding(
        &mut self,
        preparing_candidate: bool,
        address: &MemberAddress,
    ) -> Result<()> {
        self.complete_removal_worker(address.ticket.request, None);
        if preparing_candidate || self.other_process_shows(&address.output) {
            self.state.cancel_ticket(&address.output, address.ticket);
            return Ok(());
        }
        self.state
            .group_member_released(&address.output, address.ticket)
    }

    fn group_event(
        &mut self,
        group: &mut GroupWorker,
        event: Value,
        phase: WorkerEventBatchPhase,
    ) -> Result<()> {
        let candidate = group.candidate_phase.is_some();
        let preparing_candidate = candidate && !group.candidate_took_over();
        ensure!(
            event["request"] == group.worker.ticket.request,
            "stale group root event"
        );
        if video_without_audio(&event) {
            group.worker.record_video_audio(&event);
            return Ok(());
        }
        if matches!(
            event["event"].as_str(),
            Some("shared-profile-prepared" | "shared-member" | "audio-permitted")
        ) {
            // Even a queued readiness report read after stop rules out the
            // pre-source exception. It still cannot reopen any resources.
            group.terminal.source_receipt_required = true;
        }
        // Queued preparation and status reports cannot reopen a retiring
        // generation's resources (decision `shared/output-owners`).
        if transitions::group_retiring(group)
            && !is_worker_terminal_receipt(&event)
            && !matches!(
                event["event"].as_str(),
                Some(
                    "shared-member"
                        | "shared-member-stop-target"
                        | "shared-member-unbound-cancelled"
                        | "shared-member-unbound"
                        | "shared-source-retired"
                )
            )
        {
            return Ok(());
        }
        if !matches!(
            event["event"].as_str(),
            Some("shared-member" | "audio-analysis" | "page-status" | "playback-rate")
        ) {
            group.dirty = true;
        }
        if event["event"] == "shared-profile-prepared" {
            ensure!(!group.profile, "duplicate group prepared profile");
            group.profile = true;
            group.worker.sequence = 1;
            group.worker.stage = Stage::Prepared;
            if candidate {
                // Prepared in the group's one actor next to the running
                // sound and silent until `handoff_group_audio` at
                // `RetiringOld`. Without a live sound to sit next to, it
                // starts as a fresh one once the old generation is gone
                // (`advance_group_candidate`, `Confirming`).
                if group.clock.is_some()
                    && self.group_audio_accepts(&group.owner.output, &group.worker.launched.sound)
                {
                    let clock = group.clock.take();
                    self.prepare_group_audio(
                        &group.owner,
                        &group.worker.launched.sound,
                        group.worker.ticket,
                        &group.endpoint,
                        clock,
                    )?;
                    group.audio_started = true;
                }
            } else if let Some(clock) = group.clock.take() {
                self.prepare_group_audio(
                    &group.owner,
                    &group.worker.launched.sound,
                    group.worker.ticket,
                    &group.endpoint,
                    Some(clock),
                )?;
                group.audio_started = true;
            }
        } else if event["event"] == "shared-member" {
            let message = Message::parse(&serde_json::to_vec(&event["message"])?)?;
            if !matches!(
                &message,
                Message::Member {
                    event: MemberEvent::FrameInterval { .. }
                        | MemberEvent::FrameStats(_)
                        | MemberEvent::Reached(_),
                    ..
                }
            ) {
                group.dirty = true;
            }
            let detached = match &message {
                Message::Member {
                    address,
                    event: MemberEvent::Detached(_),
                } => Some(address.output.clone()),
                _ => None,
            };
            self.group_member_event(group, message)?;
            if let Some(output) = detached {
                // Rebuild timeline for the journal (decision `groups/rebuild-trace-in-log`).
                group
                    .worker
                    .trace_handoff(&format!("member-detached:{output}"));
            }
        } else if matches!(
            event["event"].as_str(),
            Some("shared-member-stop-target" | "shared-member-unbound-cancelled")
        ) {
            ensure!(
                event["request"] == group.worker.ticket.request,
                "stale member stop root"
            );
            let member = group
                .members
                .iter_mut()
                .find(|member| {
                    event["output"] == member.expected.address.output
                        && event["member_request"] == member.expected.address.ticket.request
                        && event["member_connection"] == member.expected.address.ticket.connection
                })
                .context("stale member stop target")?;
            if member.stage == MemberStage::ReleasedAfterFailure {
                return Ok(());
            }
            ensure!(
                member.stop_requested && member.stage == MemberStage::Detaching,
                "unsolicited member stop completion"
            );
            if event["event"] == "shared-member-stop-target" {
                let request = crate::manager_visual::request(&event["withdrawal"])?;
                ensure!(
                    member
                        .expected
                        .current
                        .is_some_and(|current| current.binding == request.expected)
                        && member.expected.withdrawal.is_none()
                        && member.stop_nonce == Some(request.sequence),
                    "member stop target no longer matches current binding/nonce"
                );
                member.expected.withdrawal = Some(request);
            } else {
                ensure!(
                    member.expected.current.is_none() && member.expected.withdrawal.is_none(),
                    "unbound cancellation cannot replace visual withdrawal"
                );
                // Actual clean return of an unbound, permission-closed native
                // loop, not an attached-buffer null-commit receipt.
                member.stage = MemberStage::CancelledUnbound;
                member.deadline = None;
                member.applied_interval = None;
                member.frame_stats = None;
                let output = member.expected.address.output.clone();
                self.release_member_binding(preparing_candidate, &member.expected.address)?;
                if !preparing_candidate && self.separating.contains(&group.specification.id) {
                    self.owe_separated_output(&output);
                }
                group
                    .worker
                    .trace_handoff(&format!("member-unbound-cancelled:{output}"));
            }
        } else if event["event"] == "shared-member-unbound" {
            let index = group
                .members
                .iter()
                .position(|member| {
                    event["output"] == member.expected.address.output
                        && event["member_request"] == member.expected.address.ticket.request
                        && event["member_connection"] == member.expected.address.ticket.connection
                })
                .context("unknown unbound group member")?;
            let owns_signal =
                self.owns_member_signal(group, &group.members[index].expected.address);
            let member = &mut group.members[index];
            if let Some(previous) = member.expected.current {
                member.contexts.push_back(previous);
            }
            while member.contexts.len() > 4 {
                member.contexts.pop_front();
            }
            member.expected.current = None;
            member.expected.current_lane = None;
            member.applied_interval = None;
            member.frame_stats = None;
            if !member_detached(member)
                && !matches!(member.stage, MemberStage::Detaching | MemberStage::Failed)
            {
                member.stage = MemberStage::Waiting;
                // Waiting has no gate: a Preparing/Submitted/Confirming
                // deadline would later stop this member as a presentation
                // timeout and block ExecStop (decision `manager/shared-execstop-certificate`).
                // An unbound event cannot settle a pending visual retirement.
                member.deadline = None;
            }
            // The surface also goes when the member leaves; only a member
            // that stays lost its output.
            let lost = !member.stop_requested
                && !member_detached(member)
                && !group.stopping
                && !group.crashed;
            let address = &member.expected.address;
            if lost {
                self.output_lost(&address.output)?;
            }
            if owns_signal {
                if candidate {
                    self.state
                        .candidate_unbound(&address.output, address.ticket)?;
                } else {
                    self.state
                        .group_member_unbound_for(&address.output, address.ticket)?;
                }
            }
        } else if event["event"] == "property" {
            // The root's result for a live property change (decision `groups/property-commands-target-group`);
            // a malformed report is a defect, not a reason to fail the group.
            let key = group.owner.output.clone();
            match super::properties::WorkerPropertyResult::parse(&event) {
                Ok(result) => self.on_worker_property_result(&key, result),
                Err(error) => eprintln!("manager property on {key}: {error:#}"),
            }
        } else if event["event"] == "still" {
            self.on_worker_still(&event);
        } else if event["event"] == "audio-analysis" {
            // One capture for the whole group (decision `audio/analysis-enabled-by-default`).
            super::record_analysis(&mut group.worker, &event);
        } else if event["event"] == "page-status" {
            // One browser shows the page on every output of the group.
            super::record_page_status(&mut group.worker, &event);
        } else if event["event"] == "playback-rate" {
            // The group's one media clock (status only).
            super::record_rate(&mut group.worker, &event)?;
        } else if event["event"] == "shared-source-retired" {
            ensure!(
                group.source_clean.is_none(),
                "duplicate group source retirement"
            );
            group.source_clean = Some(
                event["clean"]
                    .as_bool()
                    .context("source retirement result missing")?,
            );
        } else {
            Self::record_group_retirement(group, &event, phase)?;
        }
        Ok(())
    }

    fn record_group_retirement(
        group: &mut GroupWorker,
        event: &Value,
        phase: WorkerEventBatchPhase,
    ) -> Result<()> {
        let mut refusal = None;
        if event["event"] == "retired" {
            let ok = event["ok"].as_bool().context("retirement result missing")?;
            if let Some(kind) = event.get("refusal") {
                ensure!(
                    kind.as_str() == Some(SHARED_CONTENT_REFUSAL),
                    "invalid Shared retirement refusal"
                );
                ensure!(!ok, "successful retirement has a shared content refusal");
                if event["clean"] == true {
                    refusal = Some(
                        event["error"]
                            .as_str()
                            .filter(|reason| !reason.is_empty())
                            .context("shared content refusal diagnostic missing")?,
                    );
                }
            }
        }
        // A later receipt can prove cleanup, while the first error still
        // determines the outcome of the generation.
        let preserve_error = is_worker_terminal_receipt(event)
            && (matches!(phase, WorkerEventBatchPhase::AfterError) || group.worker.error.is_some());
        let previous_error = if preserve_error {
            group.worker.error.take()
        } else {
            None
        };
        let applied = record_retirement(&mut group.worker, event);
        if preserve_error {
            group.worker.error = previous_error;
        }
        applied?;
        if !preserve_error && let Some(reason) = refusal {
            group.terminal.refused = Some(super::bounded_reason(reason));
        }
        Ok(())
    }

    /// The running generation after its events: activation, sound, commit,
    /// member gates and retirement.
    fn advance_running_group(&mut self, group: &mut GroupWorker) -> Result<()> {
        if self.quiesce.is_none()
            && group.profile
            && !group.stopping
            && (group.terminal.audio_detached || self.group_audio_ready(&group.owner.output))
        {
            let messages = group
                .members
                .iter_mut()
                .filter(|member| member.stage == MemberStage::Prepared && !member.stop_requested)
                .map(|member| member.activate(Instant::now()))
                .collect::<Result<Vec<_>>>()?;
            for message in messages {
                group.send(message)?;
            }
        }
        // Promotion fulfills a matching launch even while audio is pending.
        // Leaving it queued would fail the healthy siblings as a blocked launch.
        if self.quiesce.is_none()
            && !self.launches.is_empty()
            && !group.stopping
            && group.members.iter().any(|member| {
                let name = &member.expected.address.output;
                !member.stop_requested
                    && !member.committed
                    && self.output_requires_recovery(name)
                    && self.desired_group_of(name).as_deref() == Some(group.process_id())
                    && !self.group_replacement_pending(group, name)
            })
        {
            self.launches
                .remove(&Launch::Group(group.specification.id.clone()));
        }
        let confirmed = group.members.iter().any(GroupMember::first_frame_confirmed);
        if self.quiesce.is_none() && confirmed && !group.audio_permitted {
            if group.audio_started && !group.terminal.audio_detached {
                self.group_audio_presented(&group.owner.output, group.worker.ticket.request)?;
            }
            if group.terminal.audio_detached || self.group_audio_live(&group.owner.output) {
                group.worker.command("permit-audio")?;
                group.worker.stage = Stage::Active;
                group.audio_permitted = true;
            }
        }
        if self.quiesce.is_none() && group.audio_permitted {
            for index in 0..group.members.len() {
                let member = &group.members[index];
                if !member.first_frame_confirmed() {
                    continue;
                }
                let name = &member.expected.address.output;
                let ticket = member.expected.address.ticket;
                if !member.committed {
                    let shown = group.effective_assignment(member);
                    let target = self.owns_member_signal(group, &member.expected.address)
                        && self.enabled.contains(name)
                        && self.desired.get(name) == Some(shown)
                        && self.generation_serves(&group.worker, shown)
                        && match self.desired_group_of(name) {
                            Some(id) => {
                                id == group.process_id()
                                    && !self.group_replacement_pending(group, name)
                            }
                            None => {
                                // The running member can be retained after a rollback.
                                !self.launch_owed_for(name)
                                    && !self.pointer_needs_separate(shown)
                                    && !self
                                        .refused(shown, &super::topology::ProjectFacts::default())
                                    && !self.candidates.get(name).is_some_and(|worker| {
                                        self.independent_candidate_wanted(name, worker)
                                    })
                            }
                        };
                    self.state.retired_old(name, ticket)?;
                    if let Err(error) = self.commit_member_frame(
                        name,
                        ticket,
                        target.then_some(group.worker.ticket.request),
                    ) {
                        if !error.is::<OutputRecoveryRequired>() {
                            return Err(error);
                        }
                        self.fail_recovery_blocked_commit(name, &bounded(&error));
                        // Recover can clear the quarantine while the normal member
                        // stop still tracks visual retirement on this generation.
                        self.state.cancel_ticket(name, ticket);
                        if let Err(error) = group.stop_member(index, self.revision) {
                            let name = &group.members[index].expected.address.output;
                            eprintln!(
                                "manager shared member {name}: stopping for recovery: {error:#}"
                            );
                        }
                        continue;
                    }
                } else {
                    self.state
                        .outputs
                        .get_mut(name)
                        .context("group output disappeared")?
                        .running = true;
                }
                let member = &mut group.members[index];
                member.committed = true;
                member.stage = MemberStage::Active;
                member.deadline = None;
            }
        }
        self.advance_group_retirement(group)?;
        if group.worker.closed || group.worker.exit.is_some() {
            ensure!(
                group.stopping && group.worker.clean == Some(true) && group.source_confirmed(),
                "{}",
                root_end(
                    &group.worker,
                    "group process closed without actual source/cleanup receipts"
                )
            );
        }
        Ok(())
    }

    fn advance_group_retirement(&mut self, group: &mut GroupWorker) -> Result<()> {
        use output_owners::{IndependentSlot, Owner};

        let retiring_root = transitions::group_retiring(group);
        for index in 0..group.members.len() {
            if !group.members[index]
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                continue;
            }
            let address = &group.members[index].expected.address;
            if group.candidate_phase.is_none()
                && !group.members[index].stop_requested
                && !self.owns_member_signal(group, address)
            {
                self.stop_superseded_member(group, index);
                continue;
            }
            let member = &mut group.members[index];
            let name = member.expected.address.output.clone();
            if member.stage == MemberStage::Detaching {
                group.dirty = true;
                member.deadline = None;
                let diagnostic = group
                    .worker
                    .retirement_diagnostic("owned worker retirement deadline elapsed");
                self.complete_removal_worker(
                    member.expected.address.ticket.request,
                    Some(&diagnostic),
                );
                let reason = MEMBER_DETACH_TIMEOUT;
                let code = wlr_control::protocol::ProblemCode::CleanupUnconfirmed;
                // Its end is in doubt; whether that needs `recover` is decided below.
                Doubt::raise(&mut member.doubt, Doubt::new(code.clone(), reason));
                let need = |member: &mut GroupMember| {
                    member.doubt.as_mut().expect("just raised").need(&name);
                };
                let owners = self.owners(&name);
                let still_showing = owners.showing.is_some();
                let showing_replacement = matches!(
                    owners.showing,
                    Some(Owner::Independent {
                        slot: IndependentSlot::Candidate,
                        ..
                    })
                );
                // A showing independent replacement still needs this member's
                // receipt before it can confirm its first frame.
                if !retiring_root
                    && (showing_replacement || !still_showing || self.launch_owed_for(&name))
                {
                    need(member);
                    self.fail_shared_member_handoff(&member.expected.address)?;
                    continue;
                }
                if owners.has_process() {
                    self.state
                        .cancel_ticket(&name, member.expected.address.ticket);
                    continue;
                }
                // Remaining group ownership gates the launches of a separating
                // group until withdrawal or scope extinction.
                if !self.separating.contains(&group.specification.id) {
                    need(member);
                }
                self.state
                    .cancel_ticket(&name, member.expected.address.ticket);
                self.record_member_failure(&name, code, reason)?;
            } else if group.candidate_phase.is_none() {
                self.state.failed(
                    &name,
                    wlr_control::protocol::ProblemCode::ActivationTimeout,
                    &format!(
                        "member presentation gate timed out, retiring only this member: {}",
                        member.stuck(Instant::now(), &group.worker.page)
                    ),
                )?;
                let nonce = self
                    .revision
                    .checked_add(1)
                    .context("member stop nonce exhausted")?;
                group.stop_member(index, nonce)?;
            }
        }
        let finished = group.members.iter().all(member_detached)
            || (group.members.iter().all(|member| member.stop_requested)
                && group.members.iter().any(GroupMember::detach_overdue));
        if finished && !group.stopping {
            if group.candidate_phase.is_some() {
                // There may still be sound from the old generation waiting
                // for the cut. Retire it too if its root has already stopped.
                self.release_candidate(group, transitions::STOPPED);
            } else {
                self.release_group_audio(&group.owner.output, group.worker.ticket.request);
            }
            group.stop()?;
        }
        Ok(())
    }

    fn stop_superseded_member(&mut self, group: &mut GroupWorker, index: usize) {
        let address = &group.members[index].expected.address;
        self.state.cancel_ticket(&address.output, address.ticket);
        if let Err(error) = group.stop_member(index, self.revision) {
            let output = &group.members[index].expected.address.output;
            eprintln!("manager shared member {output}: stopping superseded member: {error:#}");
        }
    }

    fn group_member_event(&mut self, group: &mut GroupWorker, message: Message) -> Result<()> {
        let Message::Member { address, event } = &message else {
            bail!("worker sent group stop as an event");
        };
        let index = group
            .members
            .iter()
            .position(|member| member.expected.address == *address)
            .context("stale group/member event address")?;
        let candidate = group.candidate_phase.is_some();
        let preparing_candidate = candidate && !group.candidate_took_over();
        let owns_signal = match event {
            MemberEvent::VisualState { .. } => self.owns_member_visual(group, address),
            MemberEvent::Prepared { .. }
            | MemberEvent::FirstPresent(_)
            | MemberEvent::ConfirmedPresent { .. } => self.owns_member_signal(group, address),
            MemberEvent::MemberFailed(_) => self.owns_member_failure(group, address),
            _ => false,
        };
        let member = &mut group.members[index];
        // A released member's late events cannot repopulate its frame metrics.
        if member_detached(member) {
            return Ok(());
        }
        let retiring = member.stop_requested || group.stopping || group.crashed;
        if !owns_signal
            && matches!(
                event,
                MemberEvent::Prepared { .. }
                    | MemberEvent::FirstPresent(_)
                    | MemberEvent::ConfirmedPresent { .. }
            )
        {
            if !retiring {
                self.stop_superseded_member(group, index);
            }
            return Ok(());
        }
        if group.stopping
            && !matches!(
                event,
                MemberEvent::VisualState { .. }
                    | MemberEvent::Detached(_)
                    | MemberEvent::MemberFailed(_)
            )
        {
            return Ok(());
        }
        match event {
            MemberEvent::VisualState { binding, sequence } => {
                if member
                    .expected
                    .current
                    .is_some_and(|current| *sequence <= current.sequence)
                {
                    ensure!(!owns_signal, "stale member visual sequence");
                    return Ok(());
                }
                if let Some(previous) = member.expected.current {
                    member.contexts.push_back(previous);
                }
                while member.contexts.len() > 4 {
                    member.contexts.pop_front();
                }
                member.actual_confirmed = false;
                member.expected.current = Some(FrameContext {
                    binding: *binding,
                    sequence: *sequence,
                    confirmation: 0,
                });
                member.expected.current_lane = None;
                if !retiring {
                    self.state.shown_connection(&address.output, true);
                }
                if owns_signal && self.quiesce.is_none() {
                    member.stage = MemberStage::Preparing;
                    member.deadline = Some(Instant::now() + Duration::from_secs(30));
                    self.state.group_member_bound(
                        &address.output,
                        address.ticket,
                        Instant::now(),
                    )?;
                } else if !retiring && self.quiesce.is_none() {
                    self.stop_superseded_member(group, index);
                }
            }
            MemberEvent::Prepared { receipt, .. } => {
                // Stop can overtake an already queued Prepared. The member
                // still owes retirement receipts (decision `shared/output-owners`).
                if retiring {
                    return Ok(());
                }
                let expected = [member.expected.clone()];
                ExpectedGroup::new(address.group, &expected)?.validate(&message)?;
                if self.quiesce.is_some() {
                    return Ok(());
                }
                if !member.committed {
                    ensure!(
                        self.state
                            .ready(&address.output, *receipt, Instant::now())?,
                        "stale prepared group member"
                    );
                }
                self.latency.mark(&group.worker, latency::Mark::Ready);
                member.stage = MemberStage::Prepared;
            }
            MemberEvent::FirstPresent(sent) => {
                if member.stop_requested {
                    return Ok(());
                }
                // This stream is authenticated to the one owned group process;
                // only its post-native adapter emits FirstPresent. Match the
                // frozen context, not a reconstruction from current geometry.
                let latest = member.expected.current == Some(sent.context);
                ensure!(
                    latest || member.contexts.contains(&sent.context),
                    "unknown frozen member native context"
                );
                if latest {
                    member.expected.current_lane = Some(sent.lane);
                }
                member.expected.sent = Some(*sent);
                let mut snapshot = member.expected.clone();
                snapshot.withdrawal = None; // present fact does not acknowledge retirement
                let expected = [snapshot];
                ExpectedGroup::new(address.group, &expected)?.validate(&message)?;
                member.historical_presents = member
                    .historical_presents
                    .checked_add(1)
                    .context("native present counter exhausted")?;
                if self.quiesce.is_some() || !latest || retiring {
                    return Ok(());
                }
                // A root's first present is the first current member present.
                self.latency
                    .mark(&group.worker, latency::Mark::FirstPresent);
                if member.stage == MemberStage::Submitted && sent.context.confirmation == 0 {
                    if !member.committed {
                        self.state
                            .activated(&address.output, address.ticket, Instant::now())?;
                    }
                    member.contexts.push_back(sent.context);
                    while member.contexts.len() > 4 {
                        member.contexts.pop_front();
                    }
                    member
                        .expected
                        .current
                        .as_mut()
                        .expect("known context")
                        .confirmation = 1;
                    member.stage = MemberStage::Confirming;
                    group.send(Message::Member {
                        address: address.clone(),
                        event: MemberEvent::Confirm {
                            sequence: sent.context.sequence,
                            confirmation: 1,
                        },
                    })?;
                } else {
                    ensure!(
                        member.stage == MemberStage::Confirming
                            || member.stage == MemberStage::Active,
                        "native present outside activated member gate"
                    );
                    member.actual_confirmed = sent.context.confirmation == 1;
                }
            }
            MemberEvent::ConfirmedPresent { .. } => {
                // Stop can overtake a legally queued ACK. It is neither a
                // native event nor a withdrawal receipt and cannot affect the
                // retiring member or starve its healthy sibling.
                if self.quiesce.is_some() || retiring {
                    return Ok(());
                }
                let expected = [member.expected.clone()];
                ExpectedGroup::new(address.group, &expected)?.validate(&message)?;
                ensure!(
                    member.stage == MemberStage::Confirming
                        && !member.stop_requested
                        && member.historical_presents > 0,
                    "confirmation ACK outside live post-native member gate"
                );
                member.actual_confirmed = true;
            }
            MemberEvent::Detached(receipt) => {
                let expected = [member.expected.clone()];
                ensure!(
                    ExpectedGroup::new(address.group, &expected)?.validate(&message)?
                        == Matched::DetachedVisualOnly,
                    "non-visual detach result"
                );
                ensure!(
                    member.stop_requested && member.stage == MemberStage::Detaching,
                    "unsolicited member detach"
                );
                member.stage = MemberStage::Detached;
                member.visual_receipt = Some(*receipt);
                if let Some(previous) = member.expected.current {
                    member.contexts.push_back(previous);
                }
                while member.contexts.len() > 4 {
                    member.contexts.pop_front();
                }
                member.expected.withdrawal = None;
                member.doubt = None;
                member.deadline = None;
                member.expected.current = None;
                member.expected.current_lane = None;
                member.applied_interval = None;
                member.frame_stats = None;
                self.release_member_binding(preparing_candidate, address)?;
                if !preparing_candidate && self.separating.contains(&group.specification.id) {
                    self.owe_separated_output(&address.output);
                }
            }
            MemberEvent::MemberFailed(reason) => {
                member.deadline = None;
                member.expected.current = None;
                member.expected.current_lane = None;
                member.applied_interval = None;
                member.frame_stats = None;
                if !owns_signal {
                    // The root reports this only after the native lifetime
                    // returned (or could not start). That member cannot
                    // present again, even without a visual withdrawal receipt.
                    member.stage = MemberStage::ReleasedAfterFailure;
                    member.stop_requested = true;
                    member.expected.withdrawal = None;
                    member.doubt = None;
                    self.release_member_binding(preparing_candidate, address)?;
                    if !preparing_candidate && self.separating.contains(&group.specification.id) {
                        self.owe_separated_output(&address.output);
                    }
                    return Ok(());
                }
                member.stage = MemberStage::Failed;
                if candidate {
                    // The running member keeps its output; the candidate is
                    // refused as a whole (`advance_group_candidate`).
                    // The rejection tells the user the reason alone.
                    eprintln!(
                        "manager shared group {}: candidate member {} failed",
                        group.specification.id, address.output
                    );
                    bail!("{reason}");
                }
                self.state
                    .group_member_unbound_for(&address.output, address.ticket)?;
                self.state.failed(
                    &address.output,
                    wlr_control::protocol::ProblemCode::ProcessExited,
                    reason,
                )?;
                ensure!(
                    self.quiesce.is_none(),
                    "Shared member failed during quiesce: {reason}"
                );
                // A member nobody is stopping failed under a running root:
                // the group failed (decision
                // `shared/member-failure-is-group-failure`). The error takes
                // the one failure path (`fail_group`) and the bounded restart.
                bail!("Shared member {} failed: {reason}", address.output);
            }
            MemberEvent::FrameInterval { interval_ns } => {
                // Status only, bounded by the codec; no gate depends on it. A
                // retired member keeps none, a stopping one keeps its last.
                if member.stage != MemberStage::Failed && !member.detach_overdue() {
                    member.applied_interval = Some(Duration::from_nanos(*interval_ns));
                }
            }
            MemberEvent::FrameStats(stats) => {
                // Status only, as `frame-interval`: a retired member keeps none.
                if member.stage != MemberStage::Failed && !member.detach_overdue() {
                    member.frame_stats = Some(*stats);
                }
            }
            MemberEvent::Reached(step) => {
                if let Some(activation) = &mut member.activation {
                    activation.reached(*step, Instant::now());
                }
            }
            _ => bail!("worker sent a manager command as an event"),
        }
        Ok(())
    }
}

/// Analysis state of a group: off by its wallpaper's sound, else the root's
/// report.
fn group_analysis(
    group: &GroupWorker,
    sound: &crate::config::WallpaperAudio,
) -> Option<wlr_control::protocol::AnalysisState> {
    if sound.analysis {
        group.worker.analysis.clone()
    } else {
        Some(wlr_control::protocol::AnalysisState::Off)
    }
}

#[cfg(test)]
#[path = "../tests/manager/shared_store.rs"]
mod store_tests;

#[cfg(test)]
#[path = "../tests/manager/shared_control_runtime.rs"]
mod control_tests;

#[cfg(test)]
#[path = "../tests/manager/shared_runtime.rs"]
mod runtime_tests;

#[cfg(test)]
mod stage_tests {
    use super::{MemberStage, member_wire_stage};
    use wlr_control::protocol::Stage;

    #[test]
    fn member_stages_map_to_wire_stages() {
        for (stage, bound, expected) in [
            (MemberStage::Waiting, false, Stage::WaitingForOutput),
            (MemberStage::Preparing, true, Stage::Preparing),
            (MemberStage::Prepared, true, Stage::Prepared),
            (MemberStage::Submitted, true, Stage::Activating),
            (MemberStage::Confirming, true, Stage::Activating),
            (MemberStage::Active, true, Stage::Active),
            (MemberStage::Active, false, Stage::WaitingForOutput),
            (MemberStage::Detaching, true, Stage::Retiring),
            (MemberStage::Detached, false, Stage::Stopped),
            (MemberStage::CancelledUnbound, false, Stage::Stopped),
            (MemberStage::ReleasedAfterFailure, false, Stage::Stopped),
            (MemberStage::Failed, true, Stage::Failed),
        ] {
            assert_eq!(
                member_wire_stage(stage, bound),
                expected,
                "{stage:?} bound={bound}"
            );
        }
    }
}
