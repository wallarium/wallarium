//! Which picture of the source each participant composes and what that
//! picture holds now (decision `shared/source-canvases`).
//!
//! A canvas is one picture the outputs of a source compose: its current
//! publication, its readiness and whether the source changed it since its last
//! production. The producer says which canvases are open and which canvas each
//! participant composes; a Scene or Video has the one canvas [`CanvasId::SOLE`].
use super::{invalid, source::MAX_MEMBERS};
use std::time::Instant;
use wlr_render::{RenderError, shared_scene::Publication};

/// Open canvases of one source: one per participant and one a participant
/// moves to while its old one still shows.
pub(super) const MAX_CANVASES: usize = MAX_MEMBERS + 1;

/// A canvas of one producer. Ids grow and are never reused, so a closed
/// canvas cannot hand its publication to a new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct CanvasId(u32);

impl CanvasId {
    /// The first canvas, and the only one of a single-picture source.
    pub(super) const SOLE: Self = Self(0);

    /// The id issued after this one.
    pub(super) fn next(self) -> Result<Self, RenderError> {
        self.0
            .checked_add(1)
            .map(Self)
            .ok_or_else(|| invalid("shared canvas ids are exhausted"))
    }
}

/// A set of canvases of one source, at most [`MAX_CANVASES`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CanvasSet {
    ids: [Option<CanvasId>; MAX_CANVASES],
}

impl CanvasSet {
    /// Just [`CanvasId::SOLE`].
    pub(super) fn sole() -> Self {
        let mut set = Self::default();
        set.ids[0] = Some(CanvasId::SOLE);
        set
    }

    /// Adds `id`; more than [`MAX_CANVASES`] distinct canvases is an error.
    pub(super) fn insert(&mut self, id: CanvasId) -> Result<(), RenderError> {
        if self.contains(id) {
            return Ok(());
        }
        let free = self
            .ids
            .iter_mut()
            .find(|entry| entry.is_none())
            .ok_or_else(|| invalid("a shared source opened more canvases than it has members"))?;
        *free = Some(id);
        Ok(())
    }

    pub(super) fn contains(&self, id: CanvasId) -> bool {
        self.ids.contains(&Some(id))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.ids.iter().all(Option::is_none)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = CanvasId> + '_ {
        self.ids.iter().flatten().copied()
    }
}

/// The production a canvas's outputs compose now.
pub(super) struct Current {
    pub(super) publication: Publication,
    #[cfg(all(test, feature = "bench"))]
    pub(super) elapsed: std::time::Duration,
    /// When the production started (the bench's production-age stamp).
    pub(super) produced_at: Instant,
    /// When it became composable. The reuse window counts from here: an
    /// output that waited for the lock while another produced gets the
    /// freshest publication there is, whatever the production cost.
    pub(super) ready_at: Instant,
}

/// One picture of the source.
#[derive(Default)]
pub(super) struct Canvas {
    /// The producer can show this picture (`prepared_for_activation`).
    pub(super) ready: bool,
    pub(super) current: Option<Current>,
    /// The source changed this picture since its last production.
    pub(super) changed: bool,
}

/// The open canvases of a source and the canvas each participant composes,
/// as the producer last reported them ([`Self::sync`]).
pub(super) struct Canvases {
    open: Vec<(CanvasId, Canvas)>,
    members: Vec<Option<CanvasId>>,
    /// The newest canvas ever opened; an older id may not open again.
    newest: Option<CanvasId>,
}

impl Canvases {
    /// No canvas is open and no participant composes one yet.
    pub(super) fn new(members: usize) -> Self {
        Self {
            open: Vec::with_capacity(MAX_CANVASES),
            members: vec![None; members],
            newest: None,
        }
    }

    /// Follows the producer: `open` are its open canvases, `member` the
    /// canvas of each participant. A closed canvas is dropped with its
    /// publication; a new one opens empty. Returns the participants that left
    /// a canvas they composed: they must compose again.
    pub(super) fn sync(
        &mut self,
        open: &CanvasSet,
        member: impl Fn(usize) -> Option<CanvasId>,
    ) -> Result<Vec<usize>, RenderError> {
        let mut opened = open.iter().filter(|id| self.get(*id).is_none()).peekable();
        if opened.peek().is_some() {
            let fresh = match self.newest {
                Some(newest) => newest.next()?,
                None => CanvasId::SOLE,
            };
            if opened.any(|id| id < fresh) {
                return Err(invalid("a shared source reopened a closed canvas"));
            }
        }
        let mappings = (0..self.members.len()).map(&member);
        if mappings
            .clone()
            .flatten()
            .any(|canvas| !open.contains(canvas))
        {
            return Err(invalid(
                "a shared participant composes a canvas that is not open",
            ));
        }
        self.open.retain(|(id, _)| open.contains(*id));
        for id in open.iter() {
            if self.get(id).is_none() {
                self.open.push((id, Canvas::default()));
                self.newest = self.newest.max(Some(id));
            }
        }
        let mut moved = Vec::new();
        for (index, canvas) in mappings.enumerate() {
            let before = std::mem::replace(&mut self.members[index], canvas);
            if before.is_some() && before != canvas {
                moved.push(index);
            }
        }
        Ok(moved)
    }

    /// The canvas participant `slot` composes; `None` while it has no picture.
    pub(super) fn of(&self, slot: usize) -> Option<CanvasId> {
        self.members[slot]
    }

    pub(super) fn get(&self, id: CanvasId) -> Option<&Canvas> {
        self.open
            .iter()
            .find_map(|(open, canvas)| (*open == id).then_some(canvas))
    }

    pub(super) fn get_mut(&mut self, id: CanvasId) -> Option<&mut Canvas> {
        self.open
            .iter_mut()
            .find_map(|(open, canvas)| (*open == id).then_some(canvas))
    }

    /// The canvas participant `slot` composes, if it has one.
    pub(super) fn member(&self, slot: usize) -> Option<&Canvas> {
        self.of(slot).and_then(|id| self.get(id))
    }

    /// Whether participant `slot` has a picture to show: its canvas is ready.
    pub(super) fn ready(&self, slot: usize) -> bool {
        self.member(slot).is_some_and(|canvas| canvas.ready)
    }

    /// Records the readiness of canvas `id`; returns whether it changed.
    pub(super) fn set_ready(&mut self, id: CanvasId, ready: bool) -> bool {
        self.get_mut(id)
            .is_some_and(|canvas| std::mem::replace(&mut canvas.ready, ready) != ready)
    }

    pub(super) fn ids(&self) -> impl Iterator<Item = CanvasId> + '_ {
        self.open.iter().map(|(id, _)| *id)
    }

    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = &mut Canvas> {
        self.open.iter_mut().map(|(_, canvas)| canvas)
    }

    /// The participants composing one of `canvases`.
    pub(super) fn slots_of<'a>(
        &'a self,
        canvases: &'a CanvasSet,
    ) -> impl Iterator<Item = usize> + 'a {
        self.members
            .iter()
            .enumerate()
            .filter(|(_, canvas)| canvas.is_some_and(|canvas| canvases.contains(canvas)))
            .map(|(index, _)| index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: u32) -> CanvasId {
        CanvasId(value)
    }

    fn set(ids: &[u32]) -> CanvasSet {
        let mut set = CanvasSet::default();
        for value in ids {
            set.insert(id(*value)).expect("within the limit");
        }
        set
    }

    /// Opens canvases 0 and 1; participants 0 and 1 compose 0, participant 2
    /// composes 1, participant 3 has no picture.
    fn two_canvases() -> Canvases {
        let mut canvases = Canvases::new(4);
        let moved = canvases
            .sync(&set(&[0, 1]), |slot| {
                [Some(id(0)), Some(id(0)), Some(id(1)), None][slot]
            })
            .expect("open canvases");
        assert!(moved.is_empty(), "a first picture is not a move");
        canvases
    }

    #[test]
    fn a_canvas_change_invalidates_only_the_slots_that_compose_it() {
        let canvases = two_canvases();
        assert_eq!(canvases.slots_of(&set(&[1])).collect::<Vec<_>>(), [2]);
        assert_eq!(canvases.slots_of(&set(&[0])).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(
            canvases.slots_of(&set(&[0, 1])).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(canvases.slots_of(&CanvasSet::default()).count(), 0);
    }

    #[test]
    fn a_slot_moved_to_another_canvas_composes_again() {
        let mut canvases = two_canvases();
        let moved = canvases
            .sync(&set(&[0, 1]), |slot| {
                [Some(id(0)), Some(id(1)), Some(id(1)), Some(id(0))][slot]
            })
            .expect("same canvases");
        assert_eq!(
            moved,
            [1],
            "only the slot that left a canvas composes again"
        );
        assert_eq!(canvases.of(1), Some(id(1)));
        assert_eq!(canvases.of(3), Some(id(0)));
        let moved = canvases
            .sync(&set(&[0, 1]), |slot| {
                [Some(id(0)), None, Some(id(1)), Some(id(0))][slot]
            })
            .expect("a slot loses its picture");
        assert_eq!(moved, [1]);
    }

    #[test]
    fn a_closed_canvas_drops_its_publication_and_its_id_is_not_reused() {
        let mut canvases = two_canvases();
        canvases.get_mut(id(1)).expect("open").changed = true;
        assert!(canvases.set_ready(id(1), true));
        let moved = canvases
            .sync(&set(&[0]), |slot| {
                [Some(id(0)), Some(id(0)), None, None][slot]
            })
            .expect("close canvas 1");
        assert_eq!(moved, [2]);
        assert!(canvases.get(id(1)).is_none(), "the closed canvas is gone");
        assert_eq!(canvases.ids().collect::<Vec<_>>(), [id(0)]);
        assert!(
            canvases
                .sync(&set(&[0, 1]), |slot| [Some(id(0)), None, None, None][slot])
                .is_err(),
            "a closed id never opens again"
        );
        assert_eq!(id(1).next().expect("next id"), id(2));
        canvases
            .sync(&set(&[0, 2]), |slot| {
                [Some(id(0)), None, Some(id(2)), None][slot]
            })
            .expect("a new id opens");
        let fresh = canvases.get(id(2)).expect("open");
        assert!(!fresh.ready && !fresh.changed && fresh.current.is_none());
        assert!(
            canvases
                .sync(&set(&[0, 2]), |slot| [Some(id(1)), None, None, None][slot])
                .is_err(),
            "a participant cannot compose a canvas that is not open"
        );
    }

    #[test]
    fn readiness_follows_the_canvas_of_each_slot() {
        let mut canvases = two_canvases();
        assert!((0..4).all(|slot| !canvases.ready(slot)));
        assert!(canvases.set_ready(id(0), true));
        assert!(!canvases.set_ready(id(0), true), "no edge without a change");
        assert_eq!(
            (0..4).map(|slot| canvases.ready(slot)).collect::<Vec<_>>(),
            [true, true, false, false]
        );
        assert!(canvases.set_ready(id(1), true));
        assert!(canvases.set_ready(id(0), false));
        assert_eq!(
            (0..4).map(|slot| canvases.ready(slot)).collect::<Vec<_>>(),
            [false, false, true, false]
        );
        assert!(
            !canvases.set_ready(id(7), true),
            "a closed canvas has no edge"
        );
    }

    #[test]
    fn more_canvases_than_the_limit_is_an_error() {
        let mut full = CanvasSet::default();
        for value in 0..MAX_CANVASES {
            full.insert(id(u32::try_from(value).expect("small")))
                .expect("within the limit");
        }
        full.insert(id(0))
            .expect("an open canvas is not counted twice");
        assert!(
            full.insert(id(u32::try_from(MAX_CANVASES).expect("small")))
                .is_err()
        );
        let mut canvases = Canvases::new(MAX_MEMBERS);
        canvases.sync(&full, |_| None).expect("the limit fits");
        assert_eq!(canvases.ids().count(), MAX_CANVASES);
        assert!(id(u32::MAX).next().is_err());
    }
}
