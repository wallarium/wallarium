//! Address matching for a future authenticated shared-group control stream.
//!
//! These messages and classifications grant neither sharing admission nor manager
//! effects. Prepared source/closure validation and a positive sharing profile are
//! still required. Decoded receipt numbers do not authenticate native provenance.
use std::num::NonZeroU64;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use wlr_platform::{VisualBinding, VisualWithdrawalReceipt, VisualWithdrawalRequest};

use super::{RenderReceipt, Ticket};
use crate::{
    config::{Assignment, MAX_BYTES},
    manager_visual as visual,
};

/// Allocated separately from stable config group IDs and member tickets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GroupGeneration(NonZeroU64);
impl GroupGeneration {
    pub(crate) fn new(request: u64) -> Result<Self> {
        Ok(Self(
            NonZeroU64::new(request).context("zero group generation")?,
        ))
    }

    /// The request of its process.
    pub(crate) fn request(self) -> u64 {
        self.0.get()
    }
}

/// What an activated member reaches one after another on its way to the confirmed frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PresentStep {
    /// The source has a picture for this output.
    Picture,
    /// The surface gave an image to draw into.
    Target,
    /// The picture is imported and drawn into that image.
    Drawn,
    Committed,
    /// The compositor asked for the next frame.
    Requested,
}
impl PresentStep {
    pub(crate) const ALL: [Self; 5] = [
        Self::Picture,
        Self::Target,
        Self::Drawn,
        Self::Committed,
        Self::Requested,
    ];
    fn wire(self) -> &'static str {
        match self {
            Self::Picture => "picture",
            Self::Target => "target",
            Self::Drawn => "drawn",
            Self::Committed => "committed",
            Self::Requested => "requested",
        }
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Picture => "picture",
            Self::Target => "surface image",
            Self::Drawn => "drawn frame",
            Self::Committed => "commit",
            Self::Requested => "frame request from the compositor",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MemberAddress {
    pub group: GroupGeneration,
    pub output: String,
    pub ticket: Ticket,
}

/// Lossless matching data, not a reconstructed Publication or native proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LaneSample {
    pub lifetime: u64,
    pub generation: u64,
    pub demand: u64,
    pub publication: [u64; 2],
}

/// Captured for the sent frame, before native present; never sampled afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameContext {
    pub binding: VisualBinding,
    pub sequence: u64,
    pub confirmation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SentFrame {
    pub context: FrameContext,
    pub lane: LaneSample,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MemberEvent {
    Attach(Box<Assignment>),
    Activate {
        sequence: u64,
        confirmation: u64,
    },
    Confirm {
        sequence: u64,
        confirmation: u64,
    },
    Detach(VisualWithdrawalRequest),
    VisualState {
        binding: VisualBinding,
        sequence: u64,
    },
    Prepared {
        binding: VisualBinding,
        sequence: u64,
        receipt: RenderReceipt,
    },
    FirstPresent(SentFrame),
    ConfirmedPresent {
        sent: SentFrame,
        confirmation: u64,
    },
    Detached(VisualWithdrawalReceipt),
    MemberFailed(String),
    /// The spacing of presented frames this member's output applies now (n
    /// refresh periods after the FPS mode and its power cap), for the status
    /// only. Sent by the root when the value changes; grants nothing.
    FrameInterval {
        interval_ns: u64,
    },
    /// The measured frame rate of this member's output moved (decision
    /// `protocol/status-frame-stats`): the output's own, not the group's.
    /// Status only; grants nothing.
    FrameStats(wlr_platform::FrameStats),
    /// Where the wallpaper stands among the backgrounds of this member's output.
    /// Status only; grants nothing.
    DesktopStacking(wlr_control::protocol::DesktopStacking),
    /// The member reached this step after `Activate`. Status only: it names the
    /// missing step when the presentation gate runs out.
    Reached(PresentStep),
}

/// Bounds of a reported presented-frame spacing, as for an independent worker.
const FRAME_INTERVAL_NS: std::ops::RangeInclusive<u64> = 1..=60_000_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Message {
    Member {
        address: MemberAddress,
        event: MemberEvent,
    },
    StopGroup(GroupGeneration),
}

/// Immutable caller snapshot. Old sent-frame facts and current ACK targets are
/// separate: a stale demand cannot erase a present that actually happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpectedMember {
    pub address: MemberAddress,
    pub assignment: Assignment,
    /// Absent while configured/waiting; binding can be known before a render.
    pub current: Option<FrameContext>,
    /// Absent until there is an actual expected lane/publication identity.
    pub current_lane: Option<LaneSample>,
    pub sent: Option<SentFrame>,
    pub withdrawal: Option<VisualWithdrawalRequest>,
}

pub(crate) struct ExpectedGroup<'members> {
    generation: GroupGeneration,
    members: &'members [ExpectedMember],
}

impl<'members> ExpectedGroup<'members> {
    pub(crate) fn new(
        generation: GroupGeneration,
        members: &'members [ExpectedMember],
    ) -> Result<Self> {
        // A surviving single member is legal; zero needs future producer shutdown.
        ensure!(
            (1..=4).contains(&members.len()),
            "expected group must contain 1..=4 members"
        );
        for (index, member) in members.iter().enumerate() {
            validate_address(&member.address)?;
            ensure!(
                member.address.group == generation,
                "member belongs to another group"
            );
            ensure!(
                member.assignment.output == member.address.output,
                "assignment output mismatch"
            );
            // Members are built in code; check them with the one validator.
            Assignment::from_wire(&member.assignment.to_wire())?;
            if let Some(current) = member.current {
                binding(&visual::binding_value(current.binding))?;
            }
            if let Some(lane) = member.current_lane {
                validate_lane(lane)?;
            }
            if let Some(sent) = member.sent {
                validate_frame(sent)?;
            }
            if let Some(request) = member.withdrawal {
                withdrawal_request(&visual::request_value(request))?;
                ensure!(
                    member
                        .current
                        .is_some_and(|current| request.expected == current.binding),
                    "withdrawal targets stale binding"
                );
            }
            ensure!(
                members[..index]
                    .iter()
                    .all(|other| other.address.output != member.address.output
                        && other.address.ticket != member.address.ticket),
                "duplicate member mapping"
            );
        }
        Ok(Self {
            generation,
            members,
        })
    }

    /// Matches data only. The caller must authenticate the owned stream and the
    /// actual native-present/withdrawal origin before applying any future effect.
    pub(crate) fn validate(&self, message: &Message) -> Result<Matched> {
        // Also validate directly constructed DTOs through the same bounded codec.
        message.encode()?;
        let (address, event) = match message {
            Message::StopGroup(generation) => {
                ensure!(*generation == self.generation, "stale group stop");
                return Ok(Matched::StopGroup);
            }
            Message::Member { address, event } => (address, event),
        };
        let expected = self
            .members
            .iter()
            .find(|member| member.address == *address)
            .context("unknown/stale group member address")?;
        let current = expected.current;
        let exact = |sequence, confirmation| -> Result<()> {
            let current = current.context("member has no current visual context")?;
            ensure!(
                sequence == current.sequence && confirmation == current.confirmation,
                "stale member sequence/confirmation"
            );
            Ok(())
        };
        Ok(match event {
            MemberEvent::Attach(assignment) => {
                ensure!(
                    **assignment == expected.assignment,
                    "attach assignment differs from expected member"
                );
                Matched::Attach
            }
            MemberEvent::Activate {
                sequence,
                confirmation,
            } => {
                exact(*sequence, *confirmation)?;
                Matched::Activate
            }
            MemberEvent::Confirm {
                sequence,
                confirmation,
            } => {
                exact(*sequence, *confirmation)?;
                Matched::Confirm
            }
            MemberEvent::VisualState { binding, sequence } => {
                let current = current.context("member has no current visual context")?;
                ensure!(
                    *binding == current.binding && *sequence == current.sequence,
                    "stale visual state"
                );
                Matched::VisualState
            }
            MemberEvent::Prepared {
                binding,
                sequence,
                receipt,
            } => {
                let current = current.context("member has no current visual context")?;
                ensure!(
                    *binding == current.binding
                        && *sequence == current.sequence
                        && receipt.ticket == address.ticket,
                    "stale prepared receipt"
                );
                ensure!(
                    [receipt.width, receipt.height]
                        == [binding.size.physical.width, binding.size.physical.height],
                    "prepared extent differs from binding"
                );
                Matched::Prepared
            }
            MemberEvent::FirstPresent(frame) => {
                ensure!(
                    expected.sent == Some(*frame),
                    "present differs from frozen sent frame"
                );
                Matched::Present {
                    current_identity: expected.current == Some(frame.context)
                        && expected.current_lane == Some(frame.lane),
                }
            }
            MemberEvent::ConfirmedPresent { sent, confirmation } => {
                ensure!(
                    expected.withdrawal.is_none()
                        && expected.sent == Some(*sent)
                        && expected.current_lane == Some(sent.lane)
                        && expected.current
                            == Some(FrameContext {
                                confirmation: *confirmation,
                                ..sent.context
                            })
                        && sent.context.confirmation == 0
                        && *confirmation == 1,
                    "confirmation ACK differs from current actual sent frame"
                );
                Matched::ConfirmedPresent
            }
            MemberEvent::Detach(request) => {
                ensure!(
                    expected.withdrawal == Some(*request),
                    "stale withdrawal request"
                );
                Matched::Detach
            }
            MemberEvent::Detached(receipt) => {
                ensure!(
                    expected.withdrawal == Some(receipt.request)
                        && current.is_some_and(|current| receipt.binding == current.binding),
                    "stale withdrawal receipt"
                );
                Matched::DetachedVisualOnly
            }
            MemberEvent::MemberFailed(_) => Matched::MemberFailed,
            MemberEvent::FrameInterval { .. } => Matched::FrameInterval,
            MemberEvent::FrameStats(_) => Matched::FrameStats,
            MemberEvent::DesktopStacking(_) => Matched::DesktopStacking,
            MemberEvent::Reached(_) => Matched::Reached,
        })
    }
}

/// Only a matching classification; none of these variants is an admission token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Matched {
    Attach,
    Activate,
    Confirm,
    Detach,
    StopGroup,
    VisualState,
    Prepared,
    ConfirmedPresent,
    /// Native provenance is an external precondition. A stale ACK still matches
    /// a historical actual-present fact. `current_identity` only matches the latest
    /// frame identity; existing Progress publication monotonicity checks are still
    /// required at future wiring before any demand can be cleared.
    Present {
        current_identity: bool,
    },
    DetachedVisualOnly,
    MemberFailed,
    /// Status telemetry; no gate depends on it.
    FrameInterval,
    /// Status telemetry; no gate depends on it.
    FrameStats,
    DesktopStacking,
    /// Status telemetry; no gate depends on it.
    Reached,
}

impl Message {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_BYTES, "shared control exceeds 1 MiB");
        let value: Value =
            serde_json::from_slice(bytes).context("parsing shared member control")?;
        let kind = value["kind"]
            .as_str()
            .context("missing shared control kind")?;
        if kind == "stop-group" {
            object(&value, &["kind", "group"])?;
            return Ok(Self::StopGroup(GroupGeneration::new(number(
                &value, "group",
            )?)?));
        }
        object(&value, &["kind", "member", "data"])?;
        let member = &value["member"];
        object(member, &["group", "output", "ticket"])?;
        let address = MemberAddress {
            group: GroupGeneration::new(number(member, "group")?)?,
            output: member["output"]
                .as_str()
                .context("missing member output")?
                .to_owned(),
            ticket: ticket(&member["ticket"])?,
        };
        validate_address(&address)?;
        let data = &value["data"];
        let event = match kind {
            "attach" => {
                let assignment = assignment(data)?;
                ensure!(
                    assignment.output == address.output,
                    "attach output differs from member"
                );
                MemberEvent::Attach(Box::new(assignment))
            }
            "activate" | "confirm" => {
                object(data, &["sequence", "confirmation"])?;
                let sequence = number(data, "sequence")?;
                let confirmation = number(data, "confirmation")?;
                if kind == "activate" {
                    MemberEvent::Activate {
                        sequence,
                        confirmation,
                    }
                } else {
                    MemberEvent::Confirm {
                        sequence,
                        confirmation,
                    }
                }
            }
            "detach" => MemberEvent::Detach(withdrawal_request(data)?),
            "visual-state" => {
                object(data, &["binding", "sequence"])?;
                MemberEvent::VisualState {
                    binding: binding(&data["binding"])?,
                    sequence: number(data, "sequence")?,
                }
            }
            "prepared" => {
                object(data, &["binding", "sequence", "receipt"])?;
                let raw = &data["receipt"];
                object(raw, &["ticket", "width", "height", "rgba_bytes"])?;
                let receipt = RenderReceipt {
                    ticket: ticket(&raw["ticket"])?,
                    width: u32::try_from(number(raw, "width")?)?,
                    height: u32::try_from(number(raw, "height")?)?,
                    rgba_bytes: usize::try_from(number(raw, "rgba_bytes")?)?,
                };
                receipt.validate()?;
                ensure!(
                    receipt.ticket == address.ticket,
                    "prepared ticket differs from member"
                );
                MemberEvent::Prepared {
                    binding: binding(&data["binding"])?,
                    sequence: number(data, "sequence")?,
                    receipt,
                }
            }
            "first-present" => MemberEvent::FirstPresent(frame(data)?),
            "confirmed-present" => {
                object(data, &["sent", "confirmation"])?;
                MemberEvent::ConfirmedPresent {
                    sent: frame(&data["sent"])?,
                    confirmation: number(data, "confirmation")?,
                }
            }
            "detached" => {
                object(data, &["request", "binding"])?;
                withdrawal_request(&data["request"])?;
                binding(&data["binding"])?;
                MemberEvent::Detached(visual::receipt(data)?)
            }
            "member-failed" => {
                object(data, &["reason"])?;
                let reason = data["reason"]
                    .as_str()
                    .context("missing member failure reason")?;
                ensure!(
                    !reason.is_empty() && reason.len() <= 4096,
                    "member failure reason out of bounds"
                );
                MemberEvent::MemberFailed(reason.to_owned())
            }
            "frame-interval" => {
                object(data, &["interval_ns"])?;
                let interval_ns = number(data, "interval_ns")?;
                ensure!(
                    FRAME_INTERVAL_NS.contains(&interval_ns),
                    "member frame interval must be 1 ns..60 s"
                );
                MemberEvent::FrameInterval { interval_ns }
            }
            "frame-stats" => {
                object(data, &["fps_tenths", "discarded_tenths", "source"])?;
                MemberEvent::FrameStats(crate::manager::frame_stats_from(data)?)
            }
            "desktop-stacking" => {
                object(data, &["manager", "rule", "held", "warnings"])?;
                MemberEvent::DesktopStacking(crate::manager::desktop_stacking_from(data)?)
            }
            "reached" => {
                object(data, &["step"])?;
                let step = data["step"].as_str().context("missing member step")?;
                MemberEvent::Reached(
                    PresentStep::ALL
                        .into_iter()
                        .find(|known| known.wire() == step)
                        .context("unknown member step")?,
                )
            }
            // The root runs the manager's own executable (`/proc/<pid>/fd`),
            // so a kind unknown here is a defect, never version skew.
            _ => bail!(
                "unsupported shared control kind {:?}",
                kind.chars().take(64).collect::<String>()
            ),
        };
        Ok(Self::Member { address, event })
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let value = match self {
            Self::StopGroup(group) => json!({"kind":"stop-group","group":group.0.get()}),
            Self::Member { address, event } => {
                let (kind, data) = match event {
                    MemberEvent::Attach(assignment) => ("attach", assignment.value()?),
                    MemberEvent::Activate {
                        sequence,
                        confirmation,
                    } => (
                        "activate",
                        json!({"sequence":sequence,"confirmation":confirmation}),
                    ),
                    MemberEvent::Confirm {
                        sequence,
                        confirmation,
                    } => (
                        "confirm",
                        json!({"sequence":sequence,"confirmation":confirmation}),
                    ),
                    MemberEvent::Detach(request) => ("detach", visual::request_value(*request)),
                    MemberEvent::VisualState { binding, sequence } => (
                        "visual-state",
                        json!({"binding":visual::binding_value(*binding),"sequence":sequence}),
                    ),
                    MemberEvent::Prepared {
                        binding,
                        sequence,
                        receipt,
                    } => (
                        "prepared",
                        json!({"binding":visual::binding_value(*binding),"sequence":sequence,"receipt":{"ticket":ticket_value(receipt.ticket),"width":receipt.width,"height":receipt.height,"rgba_bytes":receipt.rgba_bytes}}),
                    ),
                    MemberEvent::FirstPresent(frame) => ("first-present", frame_value(*frame)),
                    MemberEvent::ConfirmedPresent { sent, confirmation } => (
                        "confirmed-present",
                        json!({"sent":frame_value(*sent),"confirmation":confirmation}),
                    ),
                    MemberEvent::Detached(receipt) => ("detached", visual::receipt_value(*receipt)),
                    MemberEvent::MemberFailed(reason) => {
                        ("member-failed", json!({"reason":reason}))
                    }
                    MemberEvent::FrameInterval { interval_ns } => {
                        ("frame-interval", json!({"interval_ns":interval_ns}))
                    }
                    MemberEvent::FrameStats(stats) => {
                        ("frame-stats", crate::manager::frame_stats_value(*stats))
                    }
                    MemberEvent::DesktopStacking(stacking) => (
                        "desktop-stacking",
                        crate::manager::desktop_stacking_value(stacking),
                    ),
                    MemberEvent::Reached(step) => ("reached", json!({"step":step.wire()})),
                };
                json!({"kind":kind,"member":{"group":address.group.0.get(),"output":address.output,"ticket":ticket_value(address.ticket)},"data":data})
            }
        };
        let bytes = serde_json::to_vec(&value)?;
        Self::parse(&bytes)?;
        Ok(bytes)
    }
}

fn object<'value>(value: &'value Value, keys: &[&str]) -> Result<&'value Map<String, Value>> {
    let object = value
        .as_object()
        .context("shared control field must be an object")?;
    ensure!(
        object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key)),
        "unknown/missing shared control fields"
    );
    Ok(object)
}
fn number(value: &Value, name: &str) -> Result<u64> {
    value[name]
        .as_u64()
        .with_context(|| format!("invalid shared control integer {name}"))
}
fn validate_address(address: &MemberAddress) -> Result<()> {
    ensure!(address.ticket.request != 0, "zero member request");
    ensure!(
        wlr_control::protocol::valid_output_name(&address.output),
        "invalid member output"
    );
    Ok(())
}
fn ticket_value(ticket: Ticket) -> Value {
    json!({"request":ticket.request,"connection":ticket.connection})
}
fn ticket(value: &Value) -> Result<Ticket> {
    object(value, &["request", "connection"])?;
    let ticket = Ticket {
        request: number(value, "request")?,
        connection: number(value, "connection")?,
    };
    ensure!(ticket.request != 0, "zero member request");
    Ok(ticket)
}
fn assignment(value: &Value) -> Result<Assignment> {
    // The attach event carries `Assignment::value`; the one assignment
    // validator reads it back (decision `protocol/one-assignment-validator-over-wire-type`).
    Assignment::parse(value)
}
fn binding(value: &Value) -> Result<VisualBinding> {
    object(
        value,
        &[
            "connection",
            "surface",
            "geometry",
            "physical",
            "logical",
            "scale120",
        ],
    )?;
    visual::binding(value)
}
fn withdrawal_request(value: &Value) -> Result<VisualWithdrawalRequest> {
    object(value, &["nonce", "expected"])?;
    binding(&value["expected"])?;
    visual::request(value)
}
fn frame_value(frame: SentFrame) -> Value {
    json!({"binding":visual::binding_value(frame.context.binding),"sequence":frame.context.sequence,"confirmation":frame.context.confirmation,"lane":{"lifetime":frame.lane.lifetime,"generation":frame.lane.generation,"demand":frame.lane.demand,"publication":frame.lane.publication}})
}
fn frame(value: &Value) -> Result<SentFrame> {
    object(value, &["binding", "sequence", "confirmation", "lane"])?;
    let lane = &value["lane"];
    object(lane, &["lifetime", "generation", "demand", "publication"])?;
    let publication = lane["publication"]
        .as_array()
        .context("invalid Publication sample")?;
    ensure!(publication.len() == 2, "invalid Publication sample length");
    let frame = SentFrame {
        context: FrameContext {
            binding: binding(&value["binding"])?,
            sequence: number(value, "sequence")?,
            confirmation: number(value, "confirmation")?,
        },
        lane: LaneSample {
            lifetime: number(lane, "lifetime")?,
            generation: number(lane, "generation")?,
            demand: number(lane, "demand")?,
            publication: [
                publication[0].as_u64().context("invalid producer sample")?,
                publication[1].as_u64().context("invalid revision sample")?,
            ],
        },
    };
    validate_lane(frame.lane)?;
    Ok(frame)
}
fn validate_lane(lane: LaneSample) -> Result<()> {
    ensure!(
        lane.lifetime != 0
            && lane.generation != 0
            && lane.publication.into_iter().all(|value| value != 0),
        "zero lane identity/Publication sample"
    );
    Ok(())
}
fn validate_frame(sent: SentFrame) -> Result<()> {
    frame(&frame_value(sent))?;
    Ok(())
}

#[cfg(test)]
#[path = "../tests/manager/group_control.rs"]
mod tests;
