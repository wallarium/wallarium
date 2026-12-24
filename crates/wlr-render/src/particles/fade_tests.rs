//! `alphafade` with a fade-out start before the fade-in end (decision `particles/eventspawn-continuous-child`).
use super::*;

#[test]
fn overlapping_fade_follows_the_upstream_branch_order() {
    // 3047405322 Rain_Splash: fadeintime 0.5, fadeouttime 0.01.
    let mut system = super::tests::system();
    system.fade_in = 0.5;
    system.fade_out = 0.01;
    let simulation = Simulation::new(&system, 1).unwrap();
    // The fade-in goes first. Particles live two seconds.
    for (life, alpha) in [(0.25, 0.5), (0.5, 1.), (0.75, 0.25 / 0.99)] {
        let shown = simulation.particle(1, 2. * life).unwrap().color[3];
        assert!((shown - alpha).abs() < 1e-6, "{shown} at {life}");
    }
    system.fade_out = 1.5;
    assert!(Simulation::new(&system, 1).is_err());
}
