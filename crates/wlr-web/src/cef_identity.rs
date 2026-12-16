//! Host identity is observed protocol state, never a fabricated CEF document ID.
use crate::WebError;
use std::{
    num::NonZeroU32,
    sync::atomic::{AtomicU64, Ordering},
};

/// Process-local identity of one browser instance; retained across helper recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CefInstanceId(u64);
impl CefInstanceId {
    pub(crate) fn fresh() -> Result<Self, WebError> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self::allocate(&NEXT)
    }
    fn allocate(next: &AtomicU64) -> Result<Self, WebError> {
        next.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .map(Self)
        .map_err(|_| WebError::Limit("CEF host session instance exhausted"))
    }
    /// Returns the diagnostic process-local counter; do not hash an identity into it.
    pub fn get(self) -> u64 {
        self.0
    }
}
/// Number of one browser view within its instance. The first view is
/// [`CefViewId::FIRST`]; numbers are assigned in order and never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CefViewId(NonZeroU32);
impl CefViewId {
    /// The view created by launching the instance.
    pub const FIRST: Self = Self(NonZeroU32::MIN);
    /// Wire value, never zero.
    pub fn get(self) -> u32 {
        self.0.get()
    }
    /// Number of the view created after this one.
    ///
    /// # Errors
    /// `WebError::Limit` once the number space of the instance is exhausted.
    pub fn next(self) -> Result<Self, WebError> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or(WebError::Limit("CEF view number exhausted"))
    }
    /// Wire number; zero is not a view.
    pub(crate) fn from_wire(value: u32) -> Option<Self> {
        NonZeroU32::new(value).map(Self)
    }
}
/// Helper-observed main navigation/context association, independent of viewport.
/// Zero denotes starting Pending and is never valid on an actual project paint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentRevision(u64);
impl DocumentRevision {
    pub(crate) fn observed(value: u64) -> Self {
        Self(value)
    }
    /// Returns the observed monotonic revision, not a CEF renderer document ID.
    pub fn get(self) -> u64 {
        self.0
    }
}
/// Accepted desired or applied property revision, depending on its containing API.
/// A paint's zero means no synchronous callback Applied in its current document;
/// explicit desired configuration may already be nonzero while NoListener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropertyRevision(u64);
impl PropertyRevision {
    pub(crate) fn accepted(value: u64) -> Self {
        Self(value)
    }
    /// Returns this separate property revision, not a navigation revision.
    pub fn get(self) -> u64 {
        self.0
    }
}
/// Last observed synchronous user-callback result, never a paint certificate.
/// The accepted desired token may be coalesced; missing/delayed status is Pending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CefUserPropertyState {
    /// No explicit user-property configuration was supplied.
    Unconfigured,
    /// No current-document ACK of the latest accepted desired token was observed.
    Pending { desired: PropertyRevision },
    /// The synchronous callback returned (not Promise/async-side-effect completion).
    Applied {
        document: DocumentRevision,
        revision: PropertyRevision,
    },
    /// No callable listener was present. The helper retains FULL and retries with
    /// coarse backoff; ordinary readiness may remain property revision0.
    NoListener {
        document: DocumentRevision,
        desired: PropertyRevision,
    },
}
impl CefUserPropertyState {
    pub(crate) fn observed(desired: u64, document: u64, ack: Option<(u64, u64, bool)>) -> Self {
        let pending = Self::Pending {
            desired: PropertyRevision::accepted(desired),
        };
        let Some((observed, revision, applied)) = ack else {
            return pending;
        };
        if observed != document || revision != desired {
            return pending;
        }
        let document = DocumentRevision::observed(document);
        if applied {
            Self::Applied {
                document,
                revision: PropertyRevision::accepted(revision),
            }
        } else {
            Self::NoListener {
                document,
                desired: PropertyRevision::accepted(revision),
            }
        }
    }
}
/// Immutable provenance of a transport-owned project canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CefFrameIdentity {
    instance: CefInstanceId,
    view: CefViewId,
    epoch: u64,
    generation: u64,
    document: DocumentRevision,
    properties: PropertyRevision,
}
impl CefFrameIdentity {
    pub(crate) fn new(
        instance: CefInstanceId,
        view: CefViewId,
        epoch: u64,
        generation: u64,
        document: u64,
        properties: u64,
    ) -> Self {
        Self {
            instance,
            view,
            epoch,
            generation,
            document: DocumentRevision(document),
            properties: PropertyRevision(properties),
        }
    }
    /// Returns the browser instance, distinct even for two fresh epoch0 launches.
    pub fn instance(self) -> CefInstanceId {
        self.instance
    }
    /// Returns the view of the instance that painted these pixels.
    pub fn view(self) -> CefViewId {
        self.view
    }
    /// Returns the helper recovery epoch within this browser instance.
    pub fn transport_epoch(self) -> u64 {
        self.epoch
    }
    /// Returns the host viewport generation assigned to these pixels.
    pub fn viewport_generation(self) -> u64 {
        self.generation
    }
    /// Returns the helper association retained on these pixels at acceptance.
    pub fn document_revision(self) -> DocumentRevision {
        self.document
    }
    /// Returns the separately captured effective-property revision.
    pub fn property_revision(self) -> PropertyRevision {
        self.properties
    }
    pub(crate) fn with_generation(self, generation: u64) -> Self {
        Self { generation, ..self }
    }
}
/// Observed ordered publication state, not instantaneous knowledge of remote JS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CefDocumentState {
    /// No matching publication barrier has completed its host canvas copy.
    Pending(CefFrameIdentity),
    /// The exact catch-up FULL was copied; the same paint can now be prepared.
    Ready {
        /// Provenance required of a prepared/activated paint.
        identity: CefFrameIdentity,
        /// Earliest sequence covered by this readiness publication.
        through_sequence: u64,
    },
}
impl CefDocumentState {
    /// Returns the current identity; readiness still requires matching the variant.
    pub fn identity(self) -> CefFrameIdentity {
        match self {
            Self::Pending(identity) | Self::Ready { identity, .. } => identity,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ObservedDocument {
    state: CefDocumentState,
}
impl ObservedDocument {
    pub(crate) fn new(identity: CefFrameIdentity) -> Self {
        Self {
            state: CefDocumentState::Pending(identity),
        }
    }
    pub(crate) fn state(&self) -> CefDocumentState {
        self.state
    }
    pub(crate) fn pending(&mut self, identity: CefFrameIdentity) -> Result<(), WebError> {
        let old = self.state.identity();
        if identity.instance != old.instance
            || identity.view != old.view
            || identity.epoch != old.epoch
            || identity.generation < old.generation
            || identity.document.0 < old.document.0
            || (identity.document.0 == old.document.0 && identity.properties.0 < old.properties.0)
            || identity.document.0 == 0
            || (identity == old && matches!(self.state, CefDocumentState::Ready { .. }))
        {
            return Err(WebError::Limit("stale CEF document publication barrier"));
        }
        self.state = CefDocumentState::Pending(identity);
        Ok(())
    }
    pub(crate) fn copied(
        &mut self,
        identity: CefFrameIdentity,
        sequence: u64,
        ready: bool,
    ) -> Result<(), WebError> {
        if identity != self.state.identity() || identity.document.0 == 0 || sequence == 0 {
            return Err(WebError::Limit(
                "paint does not match observed CEF document",
            ));
        }
        if ready {
            if matches!(self.state, CefDocumentState::Ready { .. }) {
                return Err(WebError::Limit(
                    "duplicate CEF readiness publication barrier",
                ));
            }
            self.state = CefDocumentState::Ready {
                identity,
                through_sequence: sequence,
            };
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fresh_session_collision_and_counter_overflow_are_explicit() {
        let counter = AtomicU64::new(1);
        let a = CefInstanceId::allocate(&counter).unwrap();
        let b = CefInstanceId::allocate(&counter).unwrap();
        assert_ne!(
            CefFrameIdentity::new(a, CefViewId::FIRST, 0, 1, 1, 0),
            CefFrameIdentity::new(b, CefViewId::FIRST, 0, 1, 1, 0)
        );
        let exhausted = AtomicU64::new(u64::MAX);
        assert!(CefInstanceId::allocate(&exhausted).is_err());
        assert_eq!(exhausted.load(Ordering::Relaxed), u64::MAX);
    }
    #[test]
    fn independent_property_status_only_reports_matching_last_observed_association() {
        let pending = CefUserPropertyState::Pending {
            desired: PropertyRevision::accepted(1),
        };
        assert_eq!(CefUserPropertyState::observed(1, 1, None), pending);
        assert_eq!(
            CefUserPropertyState::observed(1, 1, Some((2, 1, true))),
            pending,
            "statuspipe cannot advance ordered document"
        );
        assert_eq!(
            CefUserPropertyState::observed(1, 2, Some((1, 99, true))),
            pending,
            "old document highrevision cannot confirm new one"
        );
        assert_eq!(
            CefUserPropertyState::observed(1, 2, Some((2, 1, false))),
            CefUserPropertyState::NoListener {
                document: DocumentRevision(2),
                desired: PropertyRevision(1)
            }
        );
        assert_eq!(
            CefUserPropertyState::observed(1, 2, Some((2, 1, true))),
            CefUserPropertyState::Applied {
                document: DocumentRevision(2),
                revision: PropertyRevision(1)
            }
        );
        assert_eq!(
            CefUserPropertyState::observed(2, 2, Some((2, 1, true))),
            CefUserPropertyState::Pending {
                desired: PropertyRevision(2)
            },
            "accepted newer desired is not applied"
        );
    }
    #[test]
    fn new_document_can_be_unapplied_then_apply_same_host_revision() {
        let instance = CefInstanceId::fresh().unwrap();
        let a = CefFrameIdentity::new(instance, CefViewId::FIRST, 0, 1, 1, 1);
        let b0 = CefFrameIdentity::new(instance, CefViewId::FIRST, 0, 1, 2, 0);
        let b1 = CefFrameIdentity::new(instance, CefViewId::FIRST, 0, 1, 2, 1);
        let mut observed = ObservedDocument::new(a);
        observed.copied(a, 1, true).unwrap();
        observed.pending(b0).unwrap();
        assert!(
            observed
                .copied(
                    CefFrameIdentity::new(instance, CefViewId::FIRST, 0, 1, 1, 99),
                    2,
                    true
                )
                .is_err()
        );
        observed.copied(b0, 3, true).unwrap();
        observed.pending(b1).unwrap();
        assert!(
            observed.pending(b0).is_err(),
            "same document property cannot regress"
        );
        observed.copied(b1, 4, true).unwrap();
        assert_eq!(
            observed.state(),
            CefDocumentState::Ready {
                identity: b1,
                through_sequence: 4
            }
        );
    }
    #[test]
    fn pending_and_exact_copy_barrier_keep_view_document_and_properties_distinct() {
        let instance = CefInstanceId::fresh().unwrap();
        let first = CefFrameIdentity::new(instance, CefViewId::FIRST, 0, 1, 1, 0);
        let mut state = ObservedDocument::new(CefFrameIdentity::new(
            instance,
            CefViewId::FIRST,
            0,
            1,
            0,
            0,
        ));
        state.pending(first).unwrap();
        state.copied(first, 1, false).unwrap();
        assert_eq!(state.state(), CefDocumentState::Pending(first));
        state.copied(first, 2, true).unwrap();
        assert_eq!(
            state.state(),
            CefDocumentState::Ready {
                identity: first,
                through_sequence: 2
            }
        );
        let resized = first.with_generation(2);
        state.pending(resized).unwrap();
        assert_eq!(resized.document_revision(), first.document_revision());
        assert!(state.copied(first, 3, true).is_err());
        let replacement = CefFrameIdentity::new(instance, CefViewId::FIRST, 0, 2, 2, 0);
        state.pending(replacement).unwrap();
        assert!(state.pending(resized).is_err());
        state.copied(replacement, 4, true).unwrap();
        assert!(state.copied(replacement, 5, true).is_err());
        let configured = CefFrameIdentity::new(instance, CefViewId::FIRST, 0, 2, 2, 1);
        state.pending(configured).unwrap();
        assert_eq!(
            configured.document_revision(),
            replacement.document_revision()
        );
        assert_ne!(
            configured.property_revision(),
            replacement.property_revision()
        );
    }
}
