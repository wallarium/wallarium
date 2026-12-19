//! Which browser view each participant of a Web source composes, and when a
//! view opens, resizes or closes (decision `web/views-follow-output-viewports`).
//!
//! Bookkeeping only, without browser or GPU: [`ViewTable`] decides and the
//! Web producer carries out its [`Action`]s in order. A view is known by its
//! canvas ([`CanvasId`]) and keyed by the viewport it paints: participants
//! with one key compose one view, participants with different keys their own
//! views. A participant whose key changes keeps composing its old view until
//! the new one shows a publication (make-before-break), unless nobody else
//! uses the old view, which then changes its size in place.
use super::canvas::{CanvasId, MAX_CANVASES};
use super::invalid;
use super::source::MAX_MEMBERS;
use wlr_render::RenderError;

// A view per participant and one view a participant moves to fit the
// browser's view limit, so opening a view is never refused for the count.
const _: () = assert!(
    MAX_MEMBERS < wlr_web::CEF_MAX_VIEWS,
    "every participant and one transition need a browser view"
);
const _: () = assert!(
    MAX_CANVASES <= wlr_web::CEF_MAX_VIEWS,
    "every canvas of a Web source is a browser view"
);

/// What the producer does to its views, in the order given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action<K> {
    /// Open a view painting `key`, shown as `canvas`.
    Open { canvas: CanvasId, key: K },
    /// The view of `canvas` paints `key` from now on.
    Resize { canvas: CanvasId, key: K },
    /// Close the view of `canvas`.
    Close { canvas: CanvasId },
}

/// Where one participant stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Member<K> {
    /// Composes `view`, which paints its key.
    Settled { view: CanvasId },
    /// Composes `from` until `to`, which paints its key, shows a publication.
    Moving { from: CanvasId, to: CanvasId },
    /// Its key has no view and another view is still pending: composes
    /// `from`, if it has one, and gets a view of `key` when none is pending.
    Waiting { from: Option<CanvasId>, key: K },
}

impl<K> Member<K> {
    /// The view the participant composes now.
    fn composes(&self) -> Option<CanvasId> {
        match *self {
            Self::Settled { view } => Some(view),
            Self::Moving { from, .. } => Some(from),
            Self::Waiting { from, .. } => from,
        }
    }

    /// Whether the participant composes `view` or moves to it.
    fn uses(&self, view: CanvasId) -> bool {
        self.composes() == Some(view) || matches!(*self, Self::Moving { to, .. } if to == view)
    }
}

/// An open view.
#[derive(Clone, Copy, Debug)]
struct View<K> {
    canvas: CanvasId,
    key: K,
    /// The view has shown a publication since it opened.
    shown: bool,
}

/// The open views of one Web source and the view each participant composes.
/// At most one view is pending at a time — opened but never shown, or only a
/// transition target — so the open views stay within
/// `MAX_MEMBERS + 1`. The last open view closes only with the
/// source.
#[derive(Clone, Debug)]
pub(super) struct ViewTable<K> {
    /// In opening order; no two have one key.
    views: Vec<View<K>>,
    members: [Option<Member<K>>; MAX_MEMBERS],
    newest: CanvasId,
}

impl<K: Copy + Eq> ViewTable<K> {
    /// The view the source opened for `key` before any participant: it is
    /// [`CanvasId::SOLE`], and the first participant with `key` composes it.
    pub(super) fn new(key: K) -> Self {
        Self {
            views: vec![View {
                canvas: CanvasId::SOLE,
                key,
                shown: false,
            }],
            members: [None; MAX_MEMBERS],
            newest: CanvasId::SOLE,
        }
    }

    /// The view participant `slot` composes; `None` while it has none (it
    /// waits for its first view, or it left).
    pub(super) fn canvas(&self, slot: usize) -> Option<CanvasId> {
        self.members
            .get(slot)
            .copied()
            .flatten()
            .and_then(|member| member.composes())
    }

    /// The open views, in opening order.
    pub(super) fn canvases(&self) -> impl Iterator<Item = CanvasId> + '_ {
        self.views.iter().map(|view| view.canvas)
    }

    /// Participant `slot` shows a surface of viewport `key`: its first
    /// surface, a resize or a returning surface.
    pub(super) fn attach(&mut self, slot: usize, key: K) -> Result<Vec<Action<K>>, RenderError> {
        let base = self.member(slot)?.and_then(|member| member.composes());
        self.members[slot] = base.map(|view| Member::Settled { view });
        let mut actions = Vec::new();
        self.place(slot, base, key, &mut actions)?;
        self.close_unused(&mut actions);
        Ok(actions)
    }

    /// Participant `slot` left the source.
    pub(super) fn leave(&mut self, slot: usize) -> Result<Vec<Action<K>>, RenderError> {
        self.member(slot)?;
        self.members[slot] = None;
        let mut actions = Vec::new();
        self.close_unused(&mut actions);
        Ok(actions)
    }

    /// Follows the views that show a publication now (`ready`): a moving
    /// participant whose target shows one settles there, and waiting
    /// participants, in slot order, get their views once none is pending.
    pub(super) fn settle(
        &mut self,
        ready: impl Fn(CanvasId) -> bool,
    ) -> Result<Vec<Action<K>>, RenderError> {
        for view in &mut self.views {
            view.shown |= ready(view.canvas);
        }
        for member in self.members.iter_mut().flatten() {
            if let Member::Moving { to, .. } = *member
                && ready(to)
            {
                *member = Member::Settled { view: to };
            }
        }
        let mut actions = Vec::new();
        self.close_unused(&mut actions);
        for slot in 0..MAX_MEMBERS {
            if let Some(Member::Waiting { from, key }) = self.members[slot] {
                self.members[slot] = from.map(|view| Member::Settled { view });
                self.place(slot, from, key, &mut actions)?;
                self.close_unused(&mut actions);
            }
        }
        Ok(actions)
    }

    fn member(&self, slot: usize) -> Result<Option<Member<K>>, RenderError> {
        self.members
            .get(slot)
            .copied()
            .ok_or_else(|| invalid("a Web view participant beyond the group's outputs"))
    }

    /// Gives participant `slot`, which composes `base` (settled there), a
    /// view of `key`.
    fn place(
        &mut self,
        slot: usize,
        base: Option<CanvasId>,
        key: K,
        actions: &mut Vec<Action<K>>,
    ) -> Result<(), RenderError> {
        if base.is_some_and(|base| self.key(base) == Some(key)) {
            return Ok(());
        }
        if let Some(open) = self.view_of(key) {
            self.members[slot] = Some(match base {
                Some(from) => Member::Moving { from, to: open },
                None => Member::Settled { view: open },
            });
            return Ok(());
        }
        // An abandoned transition target must not count as pending.
        self.close_unused(actions);
        let own = match base {
            Some(base) => (self.users(base) == 1).then_some(base),
            None => self
                .views
                .iter()
                .map(|view| view.canvas)
                .find(|view| self.users(*view) == 0),
        };
        if let Some(view) = own {
            if let Some(entry) = self.views.iter_mut().find(|entry| entry.canvas == view) {
                entry.key = key;
            }
            actions.push(Action::Resize { canvas: view, key });
            self.members[slot] = Some(Member::Settled { view });
            return Ok(());
        }
        if self.pending() {
            self.members[slot] = Some(Member::Waiting { from: base, key });
            return Ok(());
        }
        let canvas = self.newest.next()?;
        self.newest = canvas;
        self.views.push(View {
            canvas,
            key,
            shown: false,
        });
        actions.push(Action::Open { canvas, key });
        self.members[slot] = Some(match base {
            Some(from) => Member::Moving { from, to: canvas },
            None => Member::Settled { view: canvas },
        });
        Ok(())
    }

    fn key(&self, canvas: CanvasId) -> Option<K> {
        self.views
            .iter()
            .find(|view| view.canvas == canvas)
            .map(|view| view.key)
    }

    fn view_of(&self, key: K) -> Option<CanvasId> {
        self.views
            .iter()
            .find(|view| view.key == key)
            .map(|view| view.canvas)
    }

    /// Participants that compose `view` or move to it.
    fn users(&self, view: CanvasId) -> usize {
        self.members
            .iter()
            .flatten()
            .filter(|member| member.uses(view))
            .count()
    }

    /// A view is pending while it never showed a publication or no
    /// participant composes it (only transitions target it).
    fn pending(&self) -> bool {
        self.views.iter().any(|view| {
            !view.shown
                || !self
                    .members
                    .iter()
                    .flatten()
                    .any(|member| member.composes() == Some(view.canvas))
        })
    }

    /// Closes the views nobody uses, except the last open one.
    fn close_unused(&mut self, actions: &mut Vec<Action<K>>) {
        while self.views.len() > 1 {
            let Some(index) = self
                .views
                .iter()
                .position(|view| self.users(view.canvas) == 0)
            else {
                break;
            };
            let canvas = self.views.remove(index).canvas;
            actions.push(Action::Close { canvas });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const V: CanvasId = CanvasId::SOLE;

    fn id(n: u32) -> CanvasId {
        (0..n).try_fold(V, |id, _| id.next()).expect("canvas id")
    }

    /// Participants `slots` composing the first view of key 1, shown.
    fn shared(slots: &[usize]) -> ViewTable<u8> {
        let mut table = ViewTable::new(1);
        for slot in slots {
            assert_eq!(table.attach(*slot, 1).unwrap(), []);
        }
        assert_eq!(table.settle(|_| true).unwrap(), []);
        table
    }

    fn open(table: &ViewTable<u8>) -> Vec<CanvasId> {
        table.canvases().collect()
    }

    #[test]
    fn outputs_with_one_viewport_key_share_one_view() {
        let table = shared(&[0, 1, 2]);
        for slot in 0..3 {
            assert_eq!(table.canvas(slot), Some(V));
        }
        assert_eq!(table.canvas(3), None);
        assert_eq!(open(&table), [V]);
    }

    #[test]
    fn outputs_with_different_keys_get_their_own_views() {
        let mut table = shared(&[0]);
        assert_eq!(
            table.attach(1, 2).unwrap(),
            [Action::Open {
                canvas: id(1),
                key: 2
            }]
        );
        assert_eq!(table.canvas(0), Some(V));
        assert_eq!(table.canvas(1), Some(id(1)));
        assert_eq!(open(&table), [V, id(1)]);
    }

    #[test]
    fn a_sole_output_resizes_its_view_in_place() {
        let mut table = shared(&[0]);
        assert_eq!(
            table.attach(0, 2).unwrap(),
            [Action::Resize { canvas: V, key: 2 }]
        );
        assert_eq!(table.canvas(0), Some(V));
        assert_eq!(
            table.attach(0, 2).unwrap(),
            [],
            "the same key changes nothing"
        );
        assert_eq!(open(&table), [V]);
    }

    #[test]
    fn a_scale_change_moves_make_before_break() {
        let mut table = shared(&[0, 1]);
        let w = id(1);
        assert_eq!(
            table.attach(0, 2).unwrap(),
            [Action::Open { canvas: w, key: 2 }]
        );
        assert_eq!(
            table.canvas(0),
            Some(V),
            "the old view until the new one shows"
        );
        assert_eq!(table.settle(|canvas| canvas != w).unwrap(), []);
        assert_eq!(table.canvas(0), Some(V));
        assert_eq!(table.settle(|_| true).unwrap(), []);
        assert_eq!(table.canvas(0), Some(w));
        assert_eq!(table.canvas(1), Some(V), "the other output keeps its view");
        assert_eq!(open(&table), [V, w]);
    }

    #[test]
    fn a_move_to_an_open_view_waits_for_its_publication() {
        let mut table = shared(&[0]);
        let w = id(1);
        assert_eq!(
            table.attach(1, 2).unwrap(),
            [Action::Open { canvas: w, key: 2 }]
        );
        assert_eq!(table.settle(|_| true).unwrap(), []);
        assert_eq!(table.attach(0, 2).unwrap(), [], "the view is open already");
        assert_eq!(table.canvas(0), Some(V));
        assert_eq!(table.settle(|canvas| canvas != w).unwrap(), []);
        assert_eq!(table.canvas(0), Some(V));
        assert_eq!(
            table.settle(|_| true).unwrap(),
            [Action::Close { canvas: V }]
        );
        assert_eq!(table.canvas(0), Some(w));
        assert_eq!(open(&table), [w]);
    }

    #[test]
    fn a_move_back_to_the_old_key_cancels_the_pending_view() {
        let mut table = shared(&[0, 1]);
        let w = id(1);
        assert_eq!(
            table.attach(0, 2).unwrap(),
            [Action::Open { canvas: w, key: 2 }]
        );
        assert_eq!(table.attach(0, 1).unwrap(), [Action::Close { canvas: w }]);
        assert_eq!(table.canvas(0), Some(V));
        assert_eq!(open(&table), [V]);
        assert_eq!(table.settle(|_| true).unwrap(), []);
        assert_eq!(table.canvas(0), Some(V));
    }

    #[test]
    fn one_view_is_pending_at_a_time() {
        let mut table = shared(&[0, 1, 2]);
        let (w, x) = (id(1), id(2));
        assert_eq!(
            table.attach(0, 2).unwrap(),
            [Action::Open { canvas: w, key: 2 }]
        );
        assert_eq!(table.attach(1, 3).unwrap(), [], "another view is pending");
        assert_eq!(
            table.canvas(1),
            Some(V),
            "the waiting output keeps its view"
        );
        assert_eq!(table.settle(|canvas| canvas != w).unwrap(), []);
        assert_eq!(table.canvas(1), Some(V));
        assert_eq!(
            table.settle(|canvas| canvas != x).unwrap(),
            [Action::Open { canvas: x, key: 3 }]
        );
        assert_eq!(table.canvas(0), Some(w));
        assert_eq!(table.canvas(1), Some(V));
        assert_eq!(table.settle(|_| true).unwrap(), []);
        assert_eq!(table.canvas(1), Some(x));
        assert_eq!(table.canvas(2), Some(V));
        assert_eq!(open(&table), [V, w, x]);
    }

    #[test]
    fn last_output_leaving_closes_its_view() {
        let mut table = shared(&[0, 1]);
        let w = id(1);
        assert_eq!(
            table.attach(1, 2).unwrap(),
            [Action::Open { canvas: w, key: 2 }]
        );
        assert_eq!(table.settle(|_| true).unwrap(), []);
        assert_eq!(table.leave(1).unwrap(), [Action::Close { canvas: w }]);
        assert_eq!(table.canvas(1), None);
        assert_eq!(open(&table), [V]);
    }

    #[test]
    fn the_last_open_view_is_never_closed() {
        let mut table = shared(&[0, 1]);
        assert_eq!(table.leave(0).unwrap(), []);
        assert_eq!(table.leave(1).unwrap(), []);
        assert_eq!(open(&table), [V]);
        // A returning participant of another viewport takes it over in place.
        assert_eq!(
            table.attach(2, 2).unwrap(),
            [Action::Resize { canvas: V, key: 2 }]
        );
        assert_eq!(table.canvas(2), Some(V));
    }

    #[test]
    fn pointer_goes_to_the_view_the_output_composes() {
        let mut table = shared(&[0, 1, 2]);
        let w = id(1);
        assert_eq!(
            table.attach(0, 2).unwrap(),
            [Action::Open { canvas: w, key: 2 }]
        );
        assert_eq!(table.canvas(0), Some(V), "moving: the old view");
        assert_eq!(table.attach(1, 3).unwrap(), []);
        assert_eq!(table.canvas(1), Some(V), "waiting: its view");
        assert_eq!(table.attach(3, 4).unwrap(), []);
        assert_eq!(table.canvas(3), None, "waiting without a view: no page");
        assert_eq!(
            table.settle(|canvas| canvas == w).unwrap()[0],
            Action::Open {
                canvas: id(2),
                key: 3
            }
        );
        assert_eq!(table.canvas(0), Some(w), "settled: the new view");
    }

    #[derive(Clone, Copy, Debug)]
    enum Step {
        Attach(usize, u8),
        Leave(usize),
        Settle(Ready),
    }

    /// Which open views show a publication at a settle.
    #[derive(Clone, Copy, Debug)]
    enum Ready {
        Every,
        None,
        /// Every view but the newest opened canvas: a move onto it stays
        /// pending while the others settle.
        AllButNewest,
    }

    /// Keys enough for a view per participant and one transition: with
    /// fewer, distinct keys alone would bound the open views.
    const KEYS: u8 = MAX_MEMBERS as u8 + 1;

    fn steps() -> Vec<Step> {
        let mut steps = Vec::new();
        for slot in 0..MAX_MEMBERS {
            steps.extend((0..KEYS).map(|key| Step::Attach(slot, key)));
            steps.push(Step::Leave(slot));
        }
        steps.extend([
            Step::Settle(Ready::Every),
            Step::Settle(Ready::None),
            Step::Settle(Ready::AllButNewest),
        ]);
        steps
    }

    /// A table with the participants that are attached and the views the
    /// producer opened by carrying out every action.
    #[derive(Clone)]
    struct Run {
        table: ViewTable<u8>,
        attached: [bool; MAX_MEMBERS],
        opened: Vec<(CanvasId, u8)>,
    }

    impl Run {
        fn apply(&mut self, step: Step) {
            let actions = match step {
                Step::Attach(slot, key) => {
                    self.attached[slot] = true;
                    self.table.attach(slot, key)
                }
                Step::Leave(slot) => {
                    self.attached[slot] = false;
                    self.table.leave(slot)
                }
                Step::Settle(Ready::Every) => self.table.settle(|_| true),
                Step::Settle(Ready::None) => self.table.settle(|_| false),
                Step::Settle(Ready::AllButNewest) => {
                    let newest = self.table.newest;
                    self.table.settle(|canvas| canvas != newest)
                }
            }
            .expect("table step");
            for action in actions {
                match action {
                    Action::Open { canvas, key } => {
                        assert!(
                            self.opened.iter().all(|(open, _)| *open < canvas),
                            "a new view opens under a new canvas"
                        );
                        self.opened.push((canvas, key));
                    }
                    Action::Resize { canvas, key } => {
                        let view = self.opened.iter_mut().find(|(open, _)| *open == canvas);
                        view.expect("resize of an open view").1 = key;
                    }
                    Action::Close { canvas } => {
                        let index = self.opened.iter().position(|(open, _)| *open == canvas);
                        self.opened.remove(index.expect("close of an open view"));
                    }
                }
            }
        }

        fn check(&self, path: &[Step]) {
            let table = &self.table;
            let views: Vec<_> = table
                .views
                .iter()
                .map(|view| (view.canvas, view.key))
                .collect();
            assert_eq!(
                views, self.opened,
                "the actions open the table's views: {path:?}"
            );
            assert!(
                !views.is_empty() && views.len() <= MAX_MEMBERS + 1,
                "{} views: {path:?}",
                views.len()
            );
            let keys: BTreeSet<_> = views.iter().map(|(_, key)| *key).collect();
            assert_eq!(keys.len(), views.len(), "one view per key: {path:?}");
            for (slot, member) in table.members.iter().enumerate() {
                assert_eq!(
                    member.is_some(),
                    self.attached[slot],
                    "slot {slot}: {path:?}"
                );
                let Some(member) = member else { continue };
                assert!(
                    member.composes().is_some() || matches!(member, Member::Waiting { .. }),
                    "an attached participant has a view or waits: {path:?}"
                );
                let target = match *member {
                    Member::Moving { to, .. } => Some(to),
                    _ => None,
                };
                for canvas in member.composes().into_iter().chain(target) {
                    assert!(table.key(canvas).is_some(), "{canvas:?} is open: {path:?}");
                }
            }
            if views.len() > 1 {
                for (canvas, _) in &views {
                    assert!(table.users(*canvas) > 0, "{canvas:?} unused: {path:?}");
                }
            }
        }

        /// The state up to canvas numbering, which only grows, and up to
        /// key naming: the table only compares keys and every step exists
        /// for every key, so states that differ by a renaming of keys
        /// behave alike. The newest canvas matters only as whether it is
        /// still open.
        fn shape(&self) -> Vec<u16> {
            let mut named = Vec::new();
            let mut name = |key: u8| {
                let index = named
                    .iter()
                    .position(|named| *named == key)
                    .unwrap_or_else(|| {
                        named.push(key);
                        named.len() - 1
                    });
                index as u16
            };
            let index = |canvas: CanvasId| {
                self.table
                    .views
                    .iter()
                    .position(|view| view.canvas == canvas)
                    .map_or(u16::MAX, |index| index as u16)
            };
            let mut shape = Vec::new();
            for view in &self.table.views {
                shape.extend([name(view.key), u16::from(view.shown)]);
            }
            // Views open in order: only the last can be the newest canvas.
            let newest = self.table.views.last().map(|view| view.canvas) == Some(self.table.newest);
            shape.extend([u16::from(newest), u16::MAX]);
            for (slot, member) in self.table.members.iter().enumerate() {
                shape.push(u16::from(self.attached[slot]));
                shape.extend(match *member {
                    None => [0, 0, 0],
                    Some(Member::Settled { view }) => [1, index(view), 0],
                    Some(Member::Moving { from, to }) => [2, index(from), index(to)],
                    Some(Member::Waiting { from, key }) => {
                        [3, from.map_or(u16::MAX - 1, index), name(key)]
                    }
                });
            }
            shape
        }
    }

    /// Every sequence of up to six attaches (four participants, a view per
    /// participant and one more of keys), leaves and settles, explored once
    /// per distinct state in a fixed order.
    #[test]
    fn views_never_exceed_members_plus_one() {
        let steps = steps();
        let start = Run {
            table: ViewTable::new(0),
            attached: [false; MAX_MEMBERS],
            opened: vec![(V, 0)],
        };
        let mut seen = BTreeSet::from([start.shape()]);
        let mut frontier = vec![(start, Vec::new())];
        for _ in 0..6 {
            let mut next = Vec::new();
            for (run, path) in &frontier {
                for step in &steps {
                    let mut run = run.clone();
                    let mut path: Vec<Step> = path.clone();
                    path.push(*step);
                    run.apply(*step);
                    run.check(&path);
                    if seen.insert(run.shape()) {
                        next.push((run, path));
                    }
                }
            }
            frontier = next;
        }
        assert!(seen.len() > 1000, "explored {} states", seen.len());
    }
}
