use std::collections::{BTreeMap, BTreeSet};

use wlr_script::{CursorEvent, CursorEventKind, MAX_CURSOR_EVENTS};

use crate::scene_pointer::PointerEdge;

#[derive(Clone, Copy, Debug)]
pub(super) struct CursorQuad {
    pub(super) uv: [f64; 2],
    pub(super) size: [f32; 2],
    pub(super) inside_clip: bool,
}

#[derive(Clone, Debug, Default)]
pub(super) struct PointerDispatch {
    hovered: BTreeMap<u32, [f64; 2]>,
    pressed: BTreeMap<u32, [f64; 2]>,
    last_position: Option<[f64; 2]>,
}

impl PointerDispatch {
    // A press captures the layers at the native edge, before the final hover
    // sample of the tick (decision `scene/script-cursor-events`).
    pub(super) fn events(
        &mut self,
        cursor: Option<[f64; 2]>,
        inside: bool,
        edges: &[PointerEdge],
        candidates: &BTreeSet<u32>,
        mut geometry: impl FnMut(Option<usize>, u32, [f64; 2]) -> Option<CursorQuad>,
    ) -> (Vec<CursorEvent>, usize) {
        let mut events = Vec::new();
        let steps = edges.iter().copied().map(Some).chain(std::iter::once(None));
        for (index, edge) in steps.enumerate() {
            let (point, inside) = match edge {
                Some(PointerEdge::Down { point } | PointerEdge::Up { point }) => {
                    (point, point.is_some())
                }
                Some(PointerEdge::Cancel { point }) => (point, false),
                None => (cursor, inside),
            };
            // The first step always advances, even if its events must be truncated.
            // Later steps commit only when all their events fit.
            let mut staged = (index != 0).then(|| self.clone());
            let dispatch = match &mut staged {
                Some(staged) => staged,
                None => &mut *self,
            };
            let step_events =
                dispatch.step(point, inside, edge, candidates, &mut |layer, point| {
                    geometry(edge.map(|_| index), layer, point)
                });
            let remaining = MAX_CURSOR_EVENTS - events.len();
            if let Some(staged) = staged {
                if step_events.iter().map(Vec::len).sum::<usize>() > remaining {
                    return (events, index);
                }
                *self = staged;
            }
            events.extend(step_events.into_iter().flatten().take(remaining));
        }
        (events, edges.len())
    }

    fn step(
        &mut self,
        cursor: Option<[f64; 2]>,
        inside: bool,
        edge: Option<PointerEdge>,
        candidates: &BTreeSet<u32>,
        geometry: &mut impl FnMut(u32, [f64; 2]) -> Option<CursorQuad>,
    ) -> [Vec<CursorEvent>; 5] {
        let Some(point) = cursor.or(self.last_position) else {
            return Default::default();
        };
        let inside = inside && cursor.is_some();
        let moved = self.last_position != Some(point);
        let [mut leaves, mut enters, mut moves, mut buttons, mut clicks]: [Vec<_>; 5] =
            std::array::from_fn(|_| Vec::new());
        if matches!(edge, Some(PointerEdge::Down { .. }))
            && let Some([x, y]) = self.last_position
        {
            // The queue may have dropped the edge that ended this capture.
            for (layer, [u, v]) in std::mem::take(&mut self.pressed) {
                buttons.push(CursorEvent {
                    kind: CursorEventKind::Up,
                    layer,
                    captured: true,
                    world: [x, y, 0.0],
                    local: [u, v, 0.0],
                });
            }
        }
        self.last_position = Some(point);
        for &layer in candidates {
            let previous = self.hovered.get(&layer).copied();
            let captured = self.pressed.get(&layer).copied();
            if !inside && previous.is_none() && captured.is_none() {
                continue;
            }
            let quad = geometry(layer, point);
            let hovered = inside
                && quad.is_some_and(|quad| {
                    quad.inside_clip && quad.uv.iter().all(|v| (0.0..=1.0).contains(v))
                });
            // An image that became degenerate has no inverse transform. Leave
            // and captured events still carry its last valid local sample.
            let Some(local) = quad
                .map(|quad| {
                    let [u, v] = quad.uv;
                    let [width, height] = quad.size;
                    [u * f64::from(width), v * f64::from(height)]
                })
                .or(captured)
                .or(previous)
            else {
                continue;
            };
            let event = |kind, captured| CursorEvent {
                kind,
                layer,
                captured,
                world: [point[0], point[1], 0.0],
                local: [local[0], local[1], 0.0],
            };

            match (previous.is_some(), hovered) {
                (true, false) => leaves.push(event(CursorEventKind::Leave, false)),
                (false, true) => enters.push(event(CursorEventKind::Enter, false)),
                _ => {}
            }
            if hovered {
                self.hovered.insert(layer, local);
            } else if previous.is_some() {
                self.hovered.remove(&layer);
            }
            if moved && (hovered || captured.is_some()) {
                moves.push(event(CursorEventKind::Move, !hovered));
            }
            match edge {
                Some(PointerEdge::Down { .. }) if hovered => {
                    self.pressed.insert(layer, local);
                    buttons.push(event(CursorEventKind::Down, false));
                }
                Some(PointerEdge::Up { .. }) if hovered || captured.is_some() => {
                    buttons.push(event(CursorEventKind::Up, !hovered));
                    if hovered && captured.is_some() {
                        clicks.push(event(CursorEventKind::Click, false));
                    }
                }
                Some(PointerEdge::Cancel { .. }) if captured.is_some() => {
                    buttons.push(event(CursorEventKind::Up, true));
                }
                None if captured.is_some() => {
                    self.pressed.insert(layer, local);
                }
                _ => {}
            }
        }
        if matches!(
            edge,
            Some(PointerEdge::Up { .. } | PointerEdge::Cancel { .. })
        ) {
            self.pressed.clear();
        }
        [leaves, enters, moves, buttons, clicks]
    }
}

#[cfg(test)]
#[path = "../../tests/scene_script_live/cursor.rs"]
mod tests;
