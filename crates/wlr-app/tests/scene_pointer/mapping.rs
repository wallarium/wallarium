use super::*;
use wlr_platform::{
    PhysicalSize, SurfaceInputGeometry, SurfaceInputIdentity, SurfacePointerEvent, SurfaceSize,
};

fn geometry(generation: u64, revision: u64, css: [u32; 2], scale120: u32) -> SurfaceInputGeometry {
    SurfaceInputGeometry {
        identity: SurfaceInputIdentity {
            generation,
            geometry_revision: revision,
        },
        size: SurfaceSize {
            physical: PhysicalSize {
                width: css[0] * scale120 / 120,
                height: css[1] * scale120 / 120,
            },
            css_size: css,
            scale120,
        },
    }
}

fn pointer(
    geometry: SurfaceInputGeometry,
    ordinal: u64,
    kind: SurfacePointerKind,
) -> SurfaceInputEvent {
    pointer_with_left(
        geometry,
        ordinal,
        kind,
        matches!(kind, SurfacePointerKind::LeftDown { .. }),
    )
}

fn pointer_with_left(
    geometry: SurfaceInputGeometry,
    ordinal: u64,
    kind: SurfacePointerKind,
    left_pressed: bool,
) -> SurfaceInputEvent {
    SurfaceInputEvent::Pointer(SurfacePointerEvent {
        geometry,
        ordinal,
        left_pressed,
        kind,
    })
}

fn moved(position: [f64; 2]) -> SurfacePointerKind {
    SurfacePointerKind::Move { position }
}

#[test]
fn surface_uv_is_local_to_each_output_logical_size() {
    // Two outputs of a typical setup: 2560x1440 at 1.25 (logical 2048x1152)
    // and 1920x1080 at 1.0. The same logical position means different UV.
    assert_eq!(surface_uv([1024., 576.], [2048, 1152]), Some([0.5, 0.5]));
    assert_eq!(
        surface_uv([1024., 576.], [1920, 1080]),
        Some([1024. / 1920., 576. / 1080.])
    );
    assert_eq!(surface_uv([0., 0.], [1920, 1080]), Some([0., 0.]));
    assert_eq!(surface_uv([1920., 1080.], [1920, 1080]), Some([1., 1.]));
    // Fractional positions are kept; nothing rounds to pixels.
    assert_eq!(
        surface_uv([480.5, 270.25], [1920, 1080]),
        Some([480.5 / 1920., 270.25 / 1080.])
    );
    // A little outside clamps like upstream; garbage is refused.
    assert_eq!(surface_uv([-3., 1090.], [1920, 1080]), Some([0., 1.]));
    assert_eq!(surface_uv([f64::NAN, 0.], [1920, 1080]), None);
    assert_eq!(surface_uv([0., f64::INFINITY], [1920, 1080]), None);
    assert_eq!(surface_uv([1e9, 0.], [1920, 1080]), None);
    assert_eq!(surface_uv([1., 1.], [0, 1080]), None);
}

#[test]
fn per_output_pointers_track_independently_and_start_centered() {
    let left = geometry(1, 1, [2048, 1152], 150);
    let right = geometry(2, 1, [1920, 1080], 120);
    let mut a = ScenePointer::default();
    let mut b = ScenePointer::default();
    assert_eq!(a.sample(), None, "no pointer yet means neutral center");
    a.receive(SurfaceInputEvent::Geometry(left));
    b.receive(SurfaceInputEvent::Geometry(right));
    a.receive(pointer(
        left,
        1,
        SurfacePointerKind::Enter {
            position: [2048., 0.],
        },
    ));
    assert_eq!(a.sample(), Some([1., 0.]));
    assert_eq!(
        b.sample(),
        None,
        "another output never sees this surface's motion"
    );
    b.receive(pointer(right, 1, moved([480., 810.])));
    assert_eq!(b.sample(), Some([0.25, 0.75]));
    assert_eq!(a.sample(), Some([1., 0.]));
}

#[test]
fn leave_holds_last_sample_and_losing_the_surface_recenters() {
    let g = geometry(1, 1, [1000, 500], 120);
    let mut state = ScenePointer::default();
    state.receive(SurfaceInputEvent::Geometry(g));
    state.receive(pointer(g, 1, moved([250., 125.])));
    assert!(state.is_inside());
    assert_eq!(state.sample(), Some([0.25, 0.25]));
    state.receive(pointer(g, 2, SurfacePointerKind::Leave));
    assert!(!state.is_inside());
    assert_eq!(
        state.sample(),
        Some([0.25, 0.25]),
        "pointer over a window holds"
    );
    state.receive(pointer(
        g,
        3,
        SurfacePointerKind::Cancel {
            reason: PointerCancelReason::QueueOverflow,
        },
    ));
    assert_eq!(state.sample(), Some([0.25, 0.25]));
    state.receive(pointer(
        g,
        4,
        SurfacePointerKind::Cancel {
            reason: PointerCancelReason::SeatLost,
        },
    ));
    assert_eq!(state.sample(), None, "no pointer source means center");
}

#[test]
fn stale_identity_or_ordinal_never_moves_the_sample() {
    let old = geometry(1, 1, [1000, 500], 120);
    let new = geometry(1, 2, [2000, 1000], 120);
    let mut state = ScenePointer::default();
    state.receive(pointer(old, 1, moved([500., 250.])));
    assert_eq!(state.sample(), None, "an event cannot establish identity");
    state.receive(SurfaceInputEvent::Geometry(old));
    state.receive(pointer(old, 5, moved([500., 250.])));
    assert_eq!(state.sample(), Some([0.5, 0.5]));
    state.receive(pointer(old, 5, moved([0., 0.])));
    assert_eq!(state.sample(), Some([0.5, 0.5]), "duplicate ordinal");
    state.receive(SurfaceInputEvent::Geometry(new));
    assert_eq!(
        state.sample(),
        Some([0.5, 0.5]),
        "resize keeps normalized sample"
    );
    state.receive(pointer(old, 6, moved([0., 0.])));
    assert_eq!(state.sample(), Some([0.5, 0.5]), "old geometry is stale");
    state.receive(pointer(new, 1, moved([2000., 0.])));
    assert_eq!(state.sample(), Some([1., 0.]));
    state.clear();
    assert_eq!(state.sample(), None);
}

const BUTTON_POSITION: [f64; 2] = [250., 125.];
const LEFT_DOWN: SurfacePointerKind = SurfacePointerKind::LeftDown {
    position: BUTTON_POSITION,
};
const LEFT_UP: SurfacePointerKind = SurfacePointerKind::LeftUp {
    position: BUTTON_POSITION,
};
const DOWN_EDGE: PointerEdge = PointerEdge::Down {
    point: Some([0.25, 0.25]),
};
const UP_EDGE: PointerEdge = PointerEdge::Up {
    point: Some([0.25, 0.25]),
};
const CANCEL_EDGE: PointerEdge = PointerEdge::Cancel {
    point: Some([0.25, 0.25]),
};

#[test]
fn admitted_button_edges_update_the_held_state() {
    let g = geometry(1, 1, [1000, 500], 120);
    let mut state = ScenePointer::default();
    state.receive(SurfaceInputEvent::Geometry(g));
    assert!(!state.left_down());
    state.receive(pointer(g, 1, LEFT_DOWN));
    assert!(state.left_down());
    state.receive(pointer_with_left(g, 2, moved([750., 375.]), true));
    assert!(state.left_down());
    state.receive(pointer(
        g,
        3,
        SurfacePointerKind::LeftUp {
            position: [750., 375.],
        },
    ));
    assert!(!state.left_down());
    assert_eq!(
        state.edges().collect::<Vec<_>>(),
        [
            DOWN_EDGE,
            PointerEdge::Up {
                point: Some([0.75, 0.75]),
            },
        ]
    );
}

#[test]
fn stale_button_edges_cannot_press_or_release() {
    let g = geometry(1, 1, [1000, 500], 120);
    let foreign = geometry(2, 1, [1000, 500], 120);
    let mut state = ScenePointer::default();
    state.receive(pointer(g, 1, LEFT_DOWN));
    assert!(!state.left_down(), "press before geometry");
    state.receive(SurfaceInputEvent::Geometry(g));
    state.receive(pointer(foreign, 10, LEFT_DOWN));
    assert!(!state.left_down(), "press from a different surface");
    state.receive(pointer(g, 2, LEFT_DOWN));
    assert!(
        state.left_down(),
        "foreign press cannot advance the ordinal"
    );
    state.receive(pointer(g, 1, LEFT_UP));
    state.receive(pointer(foreign, 11, LEFT_UP));
    assert!(state.left_down(), "stale releases");
    state.receive(pointer(g, 3, LEFT_UP));
    state.receive(pointer(g, 3, LEFT_DOWN));
    assert!(!state.left_down(), "duplicate ordinal");
    assert_eq!(state.edges().collect::<Vec<_>>(), [DOWN_EDGE, UP_EDGE]);
}

#[test]
fn new_geometry_clears_a_press_and_duplicate_geometry_preserves_it() {
    let g = geometry(1, 1, [1000, 500], 120);
    let resized = geometry(1, 2, [2000, 1000], 120);
    let mut state = ScenePointer::default();
    state.receive(SurfaceInputEvent::Geometry(g));
    state.receive(pointer(g, 1, LEFT_DOWN));
    state.receive(SurfaceInputEvent::Geometry(g));
    assert!(state.left_down(), "duplicate geometry");
    state.receive(SurfaceInputEvent::Geometry(resized));
    assert!(!state.left_down(), "new geometry");
    assert_eq!(state.sample(), Some([0.25, 0.25]));
    assert_eq!(state.edges().collect::<Vec<_>>(), [DOWN_EDGE, CANCEL_EDGE]);
}

#[test]
fn leave_clears_the_button_even_when_the_native_release_is_suppressed() {
    let g = geometry(1, 1, [1000, 500], 120);
    let mut state = ScenePointer::default();
    state.receive(SurfaceInputEvent::Geometry(g));
    state.receive(pointer(g, 1, LEFT_DOWN));
    assert!(state.left_down());
    state.receive(pointer_with_left(g, 2, SurfacePointerKind::Leave, true));
    assert!(!state.left_down());
    assert_eq!(state.sample(), Some([0.25, 0.25]));
    assert_eq!(state.edges().collect::<Vec<_>>(), [DOWN_EDGE, CANCEL_EDGE]);
}

#[test]
fn leave_cancels_at_the_last_motion_sample() {
    let g = geometry(1, 1, [1000, 500], 120);
    let mut state = ScenePointer::default();
    state.receive(SurfaceInputEvent::Geometry(g));
    state.receive(pointer(g, 1, LEFT_DOWN));
    state.receive(pointer_with_left(g, 2, moved([750., 375.]), true));
    state.receive(pointer_with_left(g, 3, SurfacePointerKind::Leave, true));

    assert_eq!(
        state.edges().collect::<Vec<_>>(),
        [
            DOWN_EDGE,
            PointerEdge::Cancel {
                point: Some([0.75, 0.75]),
            },
        ]
    );
}

#[test]
fn every_cancellation_clears_the_button_while_it_is_physically_held() {
    for reason in [
        PointerCancelReason::SurfaceLost,
        PointerCancelReason::SeatLost,
        PointerCancelReason::GeometryChanged,
        PointerCancelReason::OutOfBounds,
        PointerCancelReason::QueueOverflow,
        PointerCancelReason::InvalidPosition,
    ] {
        let mut state = ScenePointer::default();
        let g = geometry(1, 1, [1000, 500], 120);
        state.receive(SurfaceInputEvent::Geometry(g));
        state.receive(pointer(g, 1, LEFT_DOWN));
        assert!(state.left_down(), "{reason:?}");
        state.receive(pointer_with_left(
            g,
            2,
            SurfacePointerKind::Cancel { reason },
            true,
        ));
        assert!(!state.left_down(), "{reason:?}");
        assert_eq!(
            state.edges().collect::<Vec<_>>(),
            [DOWN_EDGE, CANCEL_EDGE],
            "{reason:?}"
        );
    }
}

#[test]
fn another_seat_can_press_on_the_same_surface_after_seat_loss() {
    let g = geometry(1, 1, [1000, 500], 120);
    let mut state = ScenePointer::default();
    state.receive(SurfaceInputEvent::Geometry(g));
    state.receive(pointer(g, 1, LEFT_DOWN));
    state.receive(pointer_with_left(
        g,
        2,
        SurfacePointerKind::Cancel {
            reason: PointerCancelReason::SeatLost,
        },
        true,
    ));
    state.receive(pointer(
        g,
        3,
        SurfacePointerKind::Enter {
            position: BUTTON_POSITION,
        },
    ));
    assert!(!state.left_down(), "hover does not arm a click");
    state.receive(pointer(g, 4, LEFT_DOWN));
    assert!(state.left_down());
    assert_eq!(
        state.edges().collect::<Vec<_>>(),
        [DOWN_EDGE, CANCEL_EDGE, DOWN_EDGE]
    );
}

#[test]
fn clear_releases_the_button_and_withdraws_admission() {
    let g = geometry(1, 1, [1000, 500], 120);
    let mut state = ScenePointer::default();
    state.receive(SurfaceInputEvent::Geometry(g));
    state.receive(pointer(g, 1, LEFT_DOWN));
    assert!(state.left_down());
    state.clear();
    assert!(!state.left_down());
    state.receive(pointer(g, 2, LEFT_DOWN));
    assert!(!state.left_down(), "surface admission was withdrawn");
    assert_eq!(state.edges().collect::<Vec<_>>(), [DOWN_EDGE, CANCEL_EDGE]);
}

#[test]
fn unmappable_edge_keeps_its_kind_and_holds_the_sample() {
    let g = geometry(1, 1, [1000, 500], 120);
    let mut state = ScenePointer::default();
    state.receive(SurfaceInputEvent::Geometry(g));
    state.receive(pointer(g, 1, LEFT_DOWN));
    state.receive(pointer(
        g,
        2,
        SurfacePointerKind::LeftUp {
            position: [f64::NAN, 0.0],
        },
    ));
    assert!(!state.left_down());
    assert!(state.is_inside());
    assert_eq!(state.sample(), Some([0.25, 0.25]));
    assert_eq!(
        state.edges().collect::<Vec<_>>(),
        [DOWN_EDGE, PointerEdge::Up { point: None }]
    );
}

#[test]
fn edge_queue_drops_the_oldest_and_consumes_only_the_acknowledged_prefix() {
    let g = geometry(1, 1, [1000, 500], 120);
    let mut state = ScenePointer::default();
    state.receive(SurfaceInputEvent::Geometry(g));
    state.receive(pointer(g, 1, LEFT_DOWN));
    for ordinal in 2..=MAX_POINTER_EDGES as u64 {
        let kind = if ordinal % 2 == 0 { LEFT_UP } else { LEFT_DOWN };
        state.receive(pointer(g, ordinal, kind));
    }
    state.receive(pointer(
        g,
        MAX_POINTER_EDGES as u64 + 1,
        SurfacePointerKind::LeftDown {
            position: [750., 375.],
        },
    ));
    let latest = PointerEdge::Down {
        point: Some([0.75, 0.75]),
    };
    assert_eq!(state.edges().count(), MAX_POINTER_EDGES);
    assert_eq!(
        state.edges().next(),
        Some(PointerEdge::Cancel { point: None })
    );
    assert_eq!(state.edges().nth(1), Some(DOWN_EDGE));
    assert_eq!(state.edges().last(), Some(latest));
    state.consume_edges(MAX_POINTER_EDGES - 1);
    assert_eq!(state.edges().collect::<Vec<_>>(), [latest]);
    assert!(state.left_down());
}
