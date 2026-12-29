//! When the wallpaper is raised, on a simulated clock. The whole path is in
//! `layer_order_compositor_tests`.
use super::*;

/// A compositor that tells nothing.
fn blind() -> LayerOrder {
    LayerOrder::new("DP-1", None, Waker::noop().clone())
}

/// Shows the first frame and lets the compositor answer.
fn shown(order: &mut LayerOrder, now: Instant) {
    assert_eq!(order.frame_shown(now), Some(FirstFrame::RaiseAndConfirm));
    order.confirmed();
}

/// Turns as the loop does until `end`: now, and whenever the order asks for it.
/// Returns the raises on the way.
fn run_until(order: &mut LayerOrder, now: &mut Instant, end: Instant) -> u32 {
    let mut raises = 0;
    loop {
        if order.due(*now) {
            raises += 1;
            // The answer to the raise repeats the configure first.
            order.configured_again(*now);
            order.confirmed();
        }
        match order.deadline() {
            Some(at) if at <= end => {
                assert!(at > *now, "the loop would spin");
                *now = at;
            }
            _ => break,
        }
    }
    *now = end;
    raises
}

const fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

#[test]
fn a_repeated_configure_raises_once_after_the_layers_settle() {
    let start = Instant::now();
    let mut order = blind();
    // Before the first frame and before the answer to it the compositor speaks
    // about this surface's own arrival.
    order.configured_again(start);
    assert_eq!(order.frame_shown(start), Some(FirstFrame::RaiseAndConfirm));
    order.configured_again(start);
    assert_eq!(order.deadline(), None);
    order.confirmed();
    assert_eq!(order.frame_shown(start), None);

    // A shell starts: its panel, its background, its frames.
    order.configured_again(start);
    order.configured_again(start + SETTLE / 2);
    assert!(!order.due(start + SETTLE / 2));
    let mut now = start;
    assert_eq!(run_until(&mut order, &mut now, start + SETTLE), 1);
    assert_eq!((order.deadline(), order.undelivered()), (None, None));
}

/// A shell that crashes every five seconds changes the layers when it goes and
/// twice when it comes. The wallpaper is back within a second each time.
#[test]
fn every_restart_of_a_shell_is_answered_soon() {
    let mut now = Instant::now();
    let mut order = blind();
    shown(&mut order, now);
    for restart in 0..30 {
        let start = now + ms(5000);
        run_until(&mut order, &mut now, start);
        for after in [0, 500, 900] {
            run_until(&mut order, &mut now, start + ms(after));
            order.configured_again(now);
        }
        let raises = run_until(&mut order, &mut now, start + ms(1900));
        assert!(raises > 0, "restart {restart} left the wallpaper covered");
        assert_eq!(order.deadline(), None);
    }
}

/// A notification every three seconds is two changes: they cost ever fewer
/// raises, none is forgotten, and nobody is told that the wallpaper is covered,
/// which this compositor does not say.
#[test]
fn notifications_cost_few_raises_and_no_warning() {
    let mut now = Instant::now();
    let mut order = blind();
    shown(&mut order, now);
    let mut raises = 0;
    for _ in 0..40 {
        for pause in [1500, 1500] {
            order.configured_again(now);
            let next = now + ms(pause);
            raises += run_until(&mut order, &mut now, next);
        }
    }
    assert!((5..=10).contains(&raises), "{raises} raises in two minutes");
    let quiet = now + PAUSE.ceiling;
    assert_eq!(run_until(&mut order, &mut now, quiet), 1);
    assert_eq!((order.deadline(), order.undelivered()), (None, None));
    // After the quiet a shell is answered at once.
    order.configured_again(now);
    let soon = now + SETTLE;
    assert_eq!(run_until(&mut order, &mut now, soon), 1);
}

/// niri shows a rival at the next question, up to two seconds later.
#[test]
fn a_rival_that_is_seen_late_is_a_rival_all_the_same() {
    let start = Instant::now();
    let mut now = start;
    let mut order = blind();
    shown(&mut order, now);
    let mut raises = 0;
    while now < start + Duration::from_secs(600) {
        order.place(now, LayerPlace::Covered { by: "rival".into() });
        let next = now + CHECK_INTERVAL;
        raises += run_until(&mut order, &mut now, next);
        if now == start + ms(74_000) {
            // At 0, 2, 4, 6, 8, 10, 18, 34 and 66 s.
            assert_eq!(raises, 9);
            let told = order.undelivered().expect("the user is told");
            assert_eq!(told.warnings(), [crate::StackingWarning::StackingNotHeld]);
        }
    }
    assert!(raises <= 18, "{raises} raises in ten minutes");
    assert_eq!(order.undelivered(), None, "the warning does not flicker");
    // It gives in: the last raise lasts, and the warning goes by itself.
    let end = now + PAUSE.ceiling + PAUSE.stable;
    run_until(&mut order, &mut now, end);
    order.place(now, LayerPlace::OnTop);
    assert!(!order.due(now));
    assert!(order.undelivered().expect("the warning ends").held);
    assert_eq!(order.deadline(), None);
}

/// A rival leaves while the wallpaper waits its turn. That ends the quarrel: the
/// next shell does not pay for it.
#[test]
fn a_rival_that_leaves_by_itself_ends_the_series() {
    let cover = || LayerPlace::Covered { by: "rival".into() };
    let mut now = Instant::now();
    let mut order = blind();
    shown(&mut order, now);
    let quarrel = now + Duration::from_secs(20);
    while now < quarrel {
        order.place(now, cover());
        let next = now + ms(100);
        run_until(&mut order, &mut now, next);
    }
    assert!(order.deadline().expect("a long wait") > now + PAUSE.stable);
    order.place(now, LayerPlace::OnTop);
    let calm = now + PAUSE.stable;
    assert_eq!(run_until(&mut order, &mut now, calm), 0);
    assert!(order.undelivered().expect("the warning ends").held);
    order.place(now, cover());
    let at_once = now;
    assert_eq!(run_until(&mut order, &mut now, at_once), 1);
}

#[test]
fn a_surface_that_goes_takes_its_pending_raise_with_it() {
    let now = Instant::now();
    let mut order = blind();
    shown(&mut order, now);
    order.configured_again(now);
    order.surface_gone();
    assert_eq!(order.deadline(), None);
    assert!(!order.due(now + SETTLE));
}
