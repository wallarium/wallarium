use super::*;
use wlr_platform::{PhysicalSize, SurfaceInputIdentity, SurfaceSize};

fn geometry(generation: u64, revision: u64) -> SurfaceInputGeometry {
    SurfaceInputGeometry {
        identity: SurfaceInputIdentity {
            generation,
            geometry_revision: revision,
        },
        size: SurfaceSize {
            physical: PhysicalSize {
                width: 876,
                height: 629,
            },
            css_size: [701, 503],
            scale120: 150,
        },
    }
}

fn event(geometry: SurfaceInputGeometry, ordinal: u64) -> SurfacePointerEvent {
    SurfacePointerEvent {
        geometry,
        ordinal,
        left_pressed: false,
        kind: SurfacePointerKind::Move {
            position: [12.5, 30.75],
        },
    }
}

fn down() -> SurfacePointerKind {
    SurfacePointerKind::LeftDown {
        position: [12.9, 30.25],
    }
}
fn up() -> SurfacePointerKind {
    SurfacePointerKind::LeftUp {
        position: [12.9, 30.25],
    }
}
fn movement() -> SurfacePointerKind {
    SurfacePointerKind::Move {
        position: [12.9, 30.25],
    }
}
fn queued(state: &mut Interaction, intent: Intent) -> Vec<Command> {
    let mut commands = vec![];
    deliver(state, intent, |command| {
        commands.push(command);
        Ok::<_, ()>(Dispatch::Queued)
    })
    .unwrap();
    commands
}

#[test]
fn pointer_toggle_requires_both_switches() {
    for (manager, wallpaper, expected) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        assert_eq!(pointer_enabled(manager, wallpaper), expected);
    }
}

#[test]
fn pointer_use_of_unreadable_content_is_exclusive() {
    for pointer_use in [
        PointerUse::Ignores,
        PointerUse::PerOutput,
        PointerUse::Exclusive,
    ] {
        assert_eq!(
            pointer_use_or_assume(Ok(pointer_use), |error| panic!("{error:#}")),
            pointer_use
        );
    }

    let mut reported = Vec::new();
    assert_eq!(
        pointer_use_or_assume(Err(anyhow::anyhow!("unreadable scene")), |error| {
            reported.push(error.to_string())
        }),
        PointerUse::Exclusive
    );
    assert_eq!(reported, ["unreadable scene"]);
}

#[test]
fn pointer_use_of_kind_needs_analysis_only_for_scene() {
    use wlr_content::ProjectKind;

    assert_eq!(
        PointerUse::of_kind(ProjectKind::Web),
        Some(PointerUse::PerOutput)
    );
    assert_eq!(
        PointerUse::of_kind(ProjectKind::Video),
        Some(PointerUse::Ignores)
    );
    assert_eq!(PointerUse::of_kind(ProjectKind::Scene), None);

    for (pointer_use, takes, exclusive, grouped) in [
        (PointerUse::Ignores, false, false, false),
        (PointerUse::PerOutput, true, false, true),
        (PointerUse::Exclusive, true, true, false),
    ] {
        assert_eq!(pointer_use.takes(), takes);
        assert_eq!(pointer_use.exclusive(), exclusive);
        assert_eq!(pointer_use.taken_in(false), takes);
        assert_eq!(pointer_use.taken_in(true), grouped);
    }
}

#[test]
fn pointer_toggle_worker_policy_keeps_scene_groups_passthrough() {
    use PointerPolicy::{Passthrough, SurfaceLocal};
    use PointerUse::{Exclusive, Ignores};

    for command in ["preview", "background"] {
        assert_eq!(worker_policy(true, command, Exclusive, false), SurfaceLocal);
        assert_eq!(worker_policy(false, command, Exclusive, false), Passthrough);
        assert_eq!(worker_policy(true, command, Ignores, false), Passthrough);
        assert_eq!(worker_policy(true, command, Exclusive, true), Passthrough);
    }
    for command in ["inspect", "capture", "mirror-preview"] {
        assert_eq!(worker_policy(true, command, Exclusive, false), Passthrough);
    }
}

#[test]
fn pointer_toggle_worker_policy_enables_web_groups() {
    use PointerPolicy::{Passthrough, SurfaceLocal};
    use PointerUse::PerOutput;

    for command in ["preview", "background"] {
        for grouped in [false, true] {
            assert_eq!(
                worker_policy(true, command, PerOutput, grouped),
                SurfaceLocal
            );
            assert_eq!(
                worker_policy(false, command, PerOutput, grouped),
                Passthrough
            );
        }
    }
    for command in ["inspect", "capture", "mirror-preview"] {
        for grouped in [false, true] {
            assert_eq!(
                worker_policy(true, command, PerOutput, grouped),
                Passthrough
            );
        }
    }
}

#[test]
fn stale_geometry_and_duplicate_ordinals_never_acquire_a_consumer_target() {
    let mut admission = SurfaceAdmission::default();
    let old = geometry(1, 1);
    let new = geometry(2, 1);
    let mut target_lookups = 0;
    assert!(
        !admission.accept(&event(old, 1)),
        "an event cannot establish current identity"
    );
    assert!(admission.geometry(old));
    assert!(admission.geometry(new));
    assert!(
        !admission.geometry(old),
        "old geometry notification cannot roll current identity back"
    );
    for candidate in [
        event(old, 10),
        event(geometry(2, 2), 11),
        event(new, 0),
        event(new, 12),
        event(new, 12),
        event(new, 11),
    ] {
        if admission.accept(&candidate) {
            target_lookups += 1;
        }
    }
    assert_eq!(target_lookups, 1);
    assert!(
        !admission.geometry(new),
        "duplicate configure retains current interaction"
    );
    admission.withdraw();
    assert!(!admission.accept(&event(new, 13)));
    assert!(admission.geometry(geometry(2, 2)));
    assert!(!admission.accept(&event(new, 14)));
    assert!(admission.accept(&event(geometry(2, 2), 15)));
}

#[test]
fn fractional_requested_css_bounds_are_checked_before_one_floor() {
    assert_eq!(
        wlr_web::CefViewport::new([701, 503], 150)
            .unwrap()
            .dom_inner_size(),
        [702, 503]
    );
    assert_eq!(
        logical_dip([700.999, 502.999], [701, 503]),
        Some([700, 502])
    );
    assert_eq!(logical_dip([12.9, 30.25], [701, 503]), Some([12, 30]));
    for point in [
        [701., 0.],
        [0., 503.],
        [-0.001, 1.],
        [f64::NAN, 1.],
        [1., f64::INFINITY],
        [f64::NEG_INFINITY, 1.],
    ] {
        assert_eq!(
            logical_dip(point, [701, 503]),
            None,
            "invalid original point {point:?}"
        );
    }
}

#[test]
fn geometric_exit_cancels_and_held_move_or_trailing_up_cannot_rearm() {
    let mut state = Interaction::default();
    let intent = state.receive(down(), true, [701, 503]);
    assert_eq!(
        queued(&mut state, intent),
        [
            Command::Event(CefPointerEvent::Move { x: 12, y: 30 }),
            Command::Event(CefPointerEvent::LeftDown { x: 12, y: 30 }),
        ]
    );
    let outside = SurfacePointerKind::Move {
        position: [701.01, 20.],
    };
    let intent = state.receive(outside, true, [701, 503]);
    assert_eq!(queued(&mut state, intent), [Command::Cancel]);
    assert_eq!(state.receive(movement(), true, [701, 503]), Intent::Ignore);
    assert_eq!(state.receive(up(), false, [701, 503]), Intent::Ignore);
    let intent = state.receive(down(), true, [701, 503]);
    assert_eq!(
        queued(&mut state, intent).len(),
        2,
        "fresh Down sends Move then Down"
    );
    let intent = state.receive(up(), false, [701, 503]);
    assert_eq!(
        queued(&mut state, intent),
        [Command::Event(CefPointerEvent::LeftUp { x: 12, y: 30 })]
    );
}

#[test]
fn queue_backpressure_at_either_click_step_has_one_cancel_and_no_retry() {
    for rejected_step in [1, 2] {
        let mut state = Interaction::default();
        let intent = state.receive(down(), true, [701, 503]);
        let mut commands = vec![];
        deliver(&mut state, intent, |command| {
            commands.push(command);
            Ok::<_, ()>(if commands.len() == rejected_step {
                Dispatch::Backpressured
            } else {
                Dispatch::Queued
            })
        })
        .unwrap();
        assert_eq!(commands.len(), rejected_step + 1);
        assert_eq!(commands.last(), Some(&Command::Cancel));
        assert_eq!(
            commands
                .iter()
                .filter(|command| **command == Command::Cancel)
                .count(),
            1
        );
        assert_eq!(state.receive(movement(), true, [701, 503]), Intent::Ignore);
        assert_eq!(state.receive(up(), false, [701, 503]), Intent::Ignore);
        let fresh = state.receive(down(), true, [701, 503]);
        assert_eq!(queued(&mut state, fresh).len(), 2);
    }
}

#[test]
fn backend_cancel_and_transport_error_stop_the_click_without_followup_down() {
    let mut state = Interaction::default();
    let intent = state.receive(down(), true, [701, 503]);
    let mut commands = vec![];
    deliver(&mut state, intent, |command| {
        commands.push(command);
        Ok::<_, ()>(Dispatch::Cancelled)
    })
    .unwrap();
    assert_eq!(commands.len(), 1);
    assert_eq!(state.receive(up(), false, [701, 503]), Intent::Ignore);
    let intent = state.receive(down(), true, [701, 503]);
    assert!(deliver(&mut state, intent, |_| Err::<Dispatch, _>("transport lost")).is_err());
    assert_eq!(state.receive(movement(), true, [701, 503]), Intent::Ignore);
    assert_eq!(state.receive(up(), false, [701, 503]), Intent::Ignore);
}

#[test]
fn document_resize_or_recovery_invalidation_retains_physical_button_history() {
    let mut state = Interaction::default();
    let intent = state.receive(down(), true, [701, 503]);
    queued(&mut state, intent);
    state.invalidate();
    assert_eq!(
        state.receive(down(), true, [701, 503]),
        Intent::Ignore,
        "duplicate old Down cannot arm new target"
    );
    state.unavailable(true);
    assert_eq!(state.receive(movement(), true, [701, 503]), Intent::Ignore);
    assert_eq!(state.receive(up(), false, [701, 503]), Intent::Ignore);
    let intent = state.receive(down(), true, [701, 503]);
    assert_eq!(queued(&mut state, intent).len(), 2);
}
