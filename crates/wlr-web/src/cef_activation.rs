//! Capture-after-dispatch receipts, not compositor-commit/presentation certificates.
use crate::{CefFrameIdentity, WebError};

/// One exact FULL screenshot copied to the host after a named post-ACK request.
/// This does not certify Chromium committed callback effects or scanout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CefActivationReceipt {
    identity: CefFrameIdentity,
    sequence: u64,
}
impl CefActivationReceipt {
    pub(crate) fn copied(identity: CefFrameIdentity, sequence: u64) -> Self {
        Self { identity, sequence }
    }
    /// Whole source identity associated with these exact capture bytes.
    pub fn frame_identity(self) -> CefFrameIdentity {
        self.identity
    }
    /// Exact qualifying transport ordinal; later ordinary ordinals do not match.
    pub fn sequence(self) -> u64 {
        self.sequence
    }
}
/// Last observed activation handoff. Cached getters do not poll or consume it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CefActivationState {
    Pending(Option<CefFrameIdentity>),
    NoListenerReady {
        identity: CefFrameIdentity,
        through_sequence: u64,
    },
    Captured(CefActivationReceipt),
}
#[derive(Debug)]
pub(crate) struct ObservedActivation {
    state: CefActivationState,
    floor: u64,
    armed: bool,
}
impl ObservedActivation {
    pub fn new() -> Self {
        Self {
            state: CefActivationState::Pending(None),
            floor: 0,
            armed: false,
        }
    }
    pub fn state(&self) -> CefActivationState {
        self.state
    }
    pub fn document(&mut self, identity: CefFrameIdentity) {
        self.state = CefActivationState::Pending(Some(identity));
        self.floor = 0;
        self.armed = false;
    }
    pub fn pending(&mut self, identity: CefFrameIdentity, floor: u64) -> Result<(), WebError> {
        let current = match self.state {
            CefActivationState::Pending(current) => current,
            CefActivationState::NoListenerReady { identity, .. } => Some(identity),
            CefActivationState::Captured(receipt) => Some(receipt.frame_identity()),
        };
        let settled_floor = match self.state {
            CefActivationState::Captured(receipt) => receipt.sequence(),
            CefActivationState::NoListenerReady {
                through_sequence, ..
            } => through_sequence,
            CefActivationState::Pending(_) => self.floor,
        };
        if current != Some(identity) || floor < settled_floor {
            return Err(WebError::Limit(
                "activation Pending identity/cutoff mismatch",
            ));
        }
        self.floor = floor;
        self.armed = true;
        self.state = CefActivationState::Pending(Some(identity));
        Ok(())
    }
    pub fn accepts(&self, identity: CefFrameIdentity, sequence: u64) -> bool {
        self.armed
            && matches!(self.state, CefActivationState::Pending(Some(current)) if current == identity)
            && sequence > self.floor
    }
    pub fn copied(
        &mut self,
        identity: CefFrameIdentity,
        sequence: u64,
        kind: u8,
    ) -> Result<Option<CefActivationReceipt>, WebError> {
        if !self.accepts(identity, sequence) {
            return Err(WebError::Limit("stale activation qualifier"));
        }
        self.armed = false;
        match kind {
            1 => {
                let receipt = CefActivationReceipt::copied(identity, sequence);
                self.state = CefActivationState::Captured(receipt);
                Ok(Some(receipt))
            }
            2 => {
                self.state = CefActivationState::NoListenerReady {
                    identity,
                    through_sequence: sequence,
                };
                Ok(None)
            }
            _ => Err(WebError::Limit("invalid activation qualifier")),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn identity() -> CefFrameIdentity {
        CefFrameIdentity::new(
            crate::CefInstanceId::fresh().unwrap(),
            crate::CefViewId::FIRST,
            0,
            1,
            1,
            0,
        )
    }
    #[test]
    fn exact_capture_receipt_is_idempotent_not_a_later_ordinary_sequence() {
        let id = identity();
        let mut state = ObservedActivation::new();
        state.document(id);
        assert!(
            !state.accepts(id, 1),
            "document Ready alone is not a General activation operation"
        );
        state.pending(id, 4).unwrap();
        assert!(!state.accepts(id, 4));
        let receipt = state.copied(id, 5, 1).unwrap().unwrap();
        assert_eq!(receipt.frame_identity(), id);
        assert_eq!(receipt.sequence(), 5);
        for _ in 0..3 {
            assert_eq!(state.state(), CefActivationState::Captured(receipt));
        }
        assert_ne!(receipt, CefActivationReceipt::copied(id, 6));
        assert!(state.copied(id, 6, 1).is_err());
        assert!(
            state.pending(id, 4).is_err(),
            "old Pending cannot withdraw a settled receipt"
        );
        state.pending(id, 6).unwrap();
        assert!(
            !state.accepts(id, 5),
            "old in-flight qualifier cannot revive transition"
        );
        assert_eq!(state.state(), CefActivationState::Pending(Some(id)));
    }
    #[test]
    fn no_listener_has_no_receipt_and_new_document_cancels_old_capture() {
        let a = identity();
        let mut state = ObservedActivation::new();
        state.document(a);
        state.pending(a, 0).unwrap();
        assert_eq!(state.copied(a, 1, 2).unwrap(), None);
        assert_eq!(
            state.state(),
            CefActivationState::NoListenerReady {
                identity: a,
                through_sequence: 1
            }
        );
        let b = CefFrameIdentity::new(a.instance(), a.view(), 0, 2, 2, 0);
        state.document(b);
        assert!(!state.accepts(a, 8));
        assert!(state.pending(a, 8).is_err());
        assert_eq!(state.state(), CefActivationState::Pending(Some(b)));
    }
}
