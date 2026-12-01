//! Pure projection of an output's own native present onto its member address.
//!
//! Managed callers retain the frame's frozen
//! context when sending it and authenticate the group stream. Neither a decoded
//! wire sample nor a matching result establishes native-present provenance.
use anyhow::{Context, Result, ensure};

use crate::manager::group_control::{
    ExpectedMember, FrameContext, LaneSample, MemberAddress, MemberEvent, Message, SentFrame,
};

/// Variant B presents inline: the calling output thread has just returned from
/// its own native present of the frame whose lane sample it passes, so that
/// call is the provenance. The sample must equal the frozen sent frame.
pub(super) fn presented_inline(lane: LaneSample, expected: &ExpectedMember) -> Result<Message> {
    let sent = expected.sent.context("missing frozen sent-frame context")?;
    ensure!(
        lane == sent.lane,
        "native receipt differs from frozen sent frame"
    );
    Ok(project(&expected.address, sent.context, lane))
}

fn project(address: &MemberAddress, frozen: FrameContext, lane: LaneSample) -> Message {
    Message::Member {
        // The DTO owns its address across future transport serialization.
        address: address.clone(),
        event: MemberEvent::FirstPresent(SentFrame {
            context: frozen,
            lane,
        }),
    }
}

#[cfg(test)]
#[path = "../../tests/shared_host/managed_control.rs"]
mod tests;
