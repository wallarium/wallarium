//! Sticky native visual withdrawal; protocol ordering is not scanout feedback.
use crate::SurfaceSize;
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

/// Native identity scoped by the owning App worker/ticket, not across processes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisualBinding {
    /// Nonzero connection generation within this process.
    pub connection_generation: u64,
    /// Nonzero target generation within this connection.
    pub surface_generation: u64,
    /// Nonzero checked revision for an actual size or scale change.
    pub geometry_revision: u64,
    /// Exact logical, physical and scale geometry of this visual.
    pub size: SurfaceSize,
}
/// One opaque nonzero request nonce bound to the exact native geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisualWithdrawalRequest {
    /// App-supplied opaque nonce; zero is rejected.
    pub sequence: u64,
    /// Exact last delivered identity; stale geometry cannot retire a successor.
    pub expected: VisualBinding,
}
/// Matching same-connection sync after permanent fencing and null-buffer commit.
/// This does not establish physical scanout or the observed A/V transition bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisualWithdrawalReceipt {
    /// Original accepted request, including its nonce and expected binding.
    pub request: VisualWithdrawalRequest,
    /// Identity actually withdrawn on the retained native connection.
    pub binding: VisualBinding,
}
/// Presenter confirmation of the documented Vulkan/Wayland no-late-attach fence.
/// The guarantee exists only on Wayland targets
/// ([`crate::NativeTarget::confirms_visual_withdrawal`]); X11 gives no receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualFence {
    /// Permanent Vulkan/Wayland fence, with no acquired frame or late presenter.
    Fenced,
    /// No supported no-late-attach guarantee; no withdrawal receipt may follow.
    Unsupported,
}

static CONNECTION: AtomicU64 = AtomicU64::new(0);
const WAIT: Duration = Duration::from_millis(200);

#[derive(Debug)]
enum Phase {
    Live,
    Pending {
        request: VisualWithdrawalRequest,
        deadline: Instant,
    },
    Withdrawn {
        _receipt: VisualWithdrawalReceipt,
    },
    Failed(&'static str),
}
#[derive(Debug)]
pub(crate) struct VisualLifecycle {
    connection: u64,
    generation: u64,
    binding: Option<VisualBinding>,
    phase: Phase,
}
impl VisualLifecycle {
    pub(crate) fn new() -> Result<Self, &'static str> {
        let connection = CONNECTION
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                old.checked_add(1)
            })
            .map_err(|_| "visual connection generation exhausted")?
            + 1;
        Ok(Self {
            connection,
            generation: 0,
            binding: None,
            phase: Phase::Live,
        })
    }
    pub(crate) fn new_target(&mut self) -> Result<(), &'static str> {
        if self.fenced() {
            return Err("visual recreation after permanent fence");
        }
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or("visual surface generation exhausted")?;
        self.binding = None;
        Ok(())
    }
    /// Takes the geometry of the shown visual; returns its new identity if that changed.
    pub(crate) fn geometry(
        &mut self,
        size: SurfaceSize,
    ) -> Result<Option<VisualBinding>, &'static str> {
        if self.binding.is_some_and(|old| old.size == size) {
            return Ok(None);
        }
        // The withdrawn visual keeps the geometry it was last shown with. A surface that
        // lost its buffer is on no output any more, and a compositor may tell it the scale
        // of none, before or after the answer to the withdrawal.
        if self.fenced() {
            return Ok(None);
        }
        if self.generation == 0
            || size.css_size.contains(&0)
            || size.physical.width == 0
            || size.physical.height == 0
            || size.scale120 == 0
        {
            return Err("invalid visual geometry");
        }
        let geometry_revision = self
            .binding
            .map_or(Some(1), |old| old.geometry_revision.checked_add(1))
            .ok_or("visual geometry revision exhausted")?;
        let binding = VisualBinding {
            connection_generation: self.connection,
            surface_generation: self.generation,
            geometry_revision,
            size,
        };
        self.binding = Some(binding);
        Ok(Some(binding))
    }
    pub(crate) fn binding(&self) -> Option<VisualBinding> {
        self.binding
    }
    pub(crate) fn fenced(&self) -> bool {
        !matches!(self.phase, Phase::Live)
    }
    pub(crate) fn begin(
        &mut self,
        request: VisualWithdrawalRequest,
        now: Instant,
    ) -> Result<(), &'static str> {
        // Even a rejected withdrawal cannot reopen this visual identity.
        if self.fenced() {
            return Err("duplicate or stale visual withdrawal");
        }
        self.phase = Phase::Failed("invalid visual withdrawal request");
        if request.sequence == 0 || self.binding != Some(request.expected) {
            return self.check();
        }
        let deadline = now
            .checked_add(WAIT)
            .ok_or("visual withdrawal deadline overflow")?;
        self.phase = Phase::Pending { request, deadline };
        Ok(())
    }
    pub(crate) fn invalidate(&mut self, reason: &'static str) {
        if matches!(self.phase, Phase::Pending { .. }) {
            self.phase = Phase::Failed(reason);
        }
    }
    pub(crate) fn check(&self) -> Result<(), &'static str> {
        if let Phase::Failed(reason) = self.phase {
            Err(reason)
        } else {
            Ok(())
        }
    }
    pub(crate) fn pending_deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Pending { deadline, .. } => Some(deadline),
            _ => None,
        }
    }
    pub(crate) fn expire(&mut self, now: Instant) -> Result<(), &'static str> {
        if self
            .pending_deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            self.invalidate("visual withdrawal protocol timeout");
        }
        self.check()
    }
    pub(crate) fn complete(
        &mut self,
        request: VisualWithdrawalRequest,
        now: Instant,
    ) -> Result<Option<VisualWithdrawalReceipt>, &'static str> {
        self.expire(now)?;
        let Phase::Pending {
            request: pending, ..
        } = self.phase
        else {
            return Ok(None);
        };
        if pending != request || self.binding != Some(request.expected) {
            return Ok(None);
        }
        let receipt = VisualWithdrawalReceipt {
            request,
            binding: request.expected,
        };
        // Retain the immutable bound fact even after one-shot delivery.
        self.phase = Phase::Withdrawn { _receipt: receipt };
        Ok(Some(receipt))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PhysicalSize;
    fn size() -> SurfaceSize {
        SurfaceSize {
            physical: PhysicalSize {
                width: 64,
                height: 32,
            },
            css_size: [64, 32],
            scale120: 120,
        }
    }
    fn active() -> (VisualLifecycle, VisualWithdrawalRequest) {
        let mut visual = VisualLifecycle::new().unwrap();
        visual.new_target().unwrap();
        let binding = visual.geometry(size()).unwrap().unwrap();
        (
            visual,
            VisualWithdrawalRequest {
                sequence: 7,
                expected: binding,
            },
        )
    }
    #[test]
    fn sync_receipt_requires_exact_request_and_identity_once() {
        let (mut visual, request) = active();
        let now = Instant::now();
        visual.begin(request, now).unwrap();
        assert!(visual.fenced());
        let mut wrong = request;
        wrong.sequence += 1;
        assert!(visual.complete(wrong, now).unwrap().is_none());
        wrong = request;
        wrong.expected.connection_generation += 1;
        assert!(visual.complete(wrong, now).unwrap().is_none());
        wrong = request;
        wrong.expected.surface_generation += 1;
        assert!(visual.complete(wrong, now).unwrap().is_none());
        wrong = request;
        wrong.expected.geometry_revision += 1;
        assert!(visual.complete(wrong, now).unwrap().is_none());
        wrong = request;
        wrong.expected.size.scale120 += 1;
        assert!(visual.complete(wrong, now).unwrap().is_none());
        assert_eq!(
            visual.complete(request, now).unwrap(),
            Some(VisualWithdrawalReceipt {
                request,
                binding: request.expected
            })
        );
        assert!(visual.complete(request, now).unwrap().is_none());
        assert!(visual.new_target().is_err());
        assert!(visual.begin(request, now).is_err());
        assert!(visual.fenced());
    }
    #[test]
    fn timeout_and_native_failure_are_permanent_without_late_ack() {
        for reason in [
            "output removed",
            "surface closed",
            "connection disconnected",
            "run deadline",
        ] {
            let (mut visual, request) = active();
            let now = Instant::now();
            visual.begin(request, now).unwrap();
            visual.invalidate(reason);
            assert_eq!(visual.complete(request, now).unwrap_err(), reason);
            assert!(visual.new_target().is_err());
            assert!(visual.fenced());
        }
        let (mut visual, request) = active();
        let now = Instant::now();
        visual.begin(request, now).unwrap();
        assert!(visual.complete(request, now + WAIT).is_err());
        assert!(visual.complete(request, now + WAIT + WAIT).is_err());
    }
    #[test]
    fn a_withdrawn_visual_keeps_its_last_shown_geometry() {
        let mut other = size();
        other.scale120 = 180;
        for before_the_answer in [true, false] {
            let (mut visual, request) = active();
            let now = Instant::now();
            visual.begin(request, now).unwrap();
            if before_the_answer {
                assert_eq!(visual.geometry(other).unwrap(), None);
            }
            let receipt = visual.complete(request, now).unwrap().unwrap();
            assert_eq!(receipt.binding, request.expected);
            assert_eq!(visual.geometry(other).unwrap(), None);
            assert_eq!(visual.binding(), Some(request.expected));
            visual.check().unwrap();
        }
    }
    #[test]
    fn always_on_geometry_and_checked_generation_do_not_depend_on_pointer_policy() {
        let (mut visual, request) = active();
        assert!(visual.geometry(size()).unwrap().is_none());
        let mut changed = size();
        changed.css_size[0] += 1;
        assert_eq!(
            visual.geometry(changed).unwrap().unwrap().geometry_revision,
            2
        );
        assert!(visual.begin(request, Instant::now()).is_err());
        assert!(visual.fenced());
        let (mut visual, _) = active();
        visual.generation = u64::MAX;
        assert!(visual.new_target().is_err());
        let (mut visual, _) = active();
        visual.binding.as_mut().unwrap().geometry_revision = u64::MAX;
        assert!(visual.geometry(changed).is_err());
        let (mut visual, mut request) = active();
        request.sequence = 0;
        assert!(visual.begin(request, Instant::now()).is_err());
        assert!(visual.fenced());
    }
}
