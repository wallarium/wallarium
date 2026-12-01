//! `alphafade` with a fade-out start before the fade-in end (decision `particles/eventspawn-continuous-child`).
use super::*;

#[test]
fn overlapping_fade_follows_the_upstream_branch_order() {
    // 3047405322 Rain_Splash: fadeintime 0.5, fadeouttime 0.01.
    assert!(
        (alpha(0.25, 0.5, 0.01) - 0.5).abs() < 1e-6,
        "fade-in branch first"
    );
    assert!((alpha(0.5, 0.5, 0.01) - 1.0).abs() < 1e-6);
    let after = alpha(0.75, 0.5, 0.01);
    assert!((after - 0.25 / 0.99).abs() < 1e-6, "{after}");
    let mut system = super::tests::system();
    system.fade_in = 0.5;
    system.fade_out = 0.01;
    assert!(Simulation::new(&system, 1).is_ok());
    system.fade_out = 1.5;
    assert!(Simulation::new(&system, 1).is_err());
}
