use super::*;
use crate::particles::{Simulation, tests::system};

fn law() -> Law {
    Law::new(&system())
}

fn birth(x: f32) -> Birth {
    let lifespan = crate::particles::Lifespan {
        birth: 1,
        born: Duration::ZERO,
        dies: Duration::from_secs(2),
    };
    let mut birth = Simulation::new(&system(), 1).unwrap().birth(lifespan);
    birth.position = [x, 0., 0.];
    birth.velocity = [1., 0., 0.];
    birth
}

fn shown(cells: &mut Cells, cell: Cell, seconds: u64) -> f32 {
    let now = seconds * SECOND;
    cells.blocks_mut()[cell.block()]
        .advance(&law(), None, now)
        .position[0][cell.lane()]
}

#[test]
fn a_particle_keeps_its_cell_and_a_freed_one_goes_to_the_next_birth() {
    let mut cells = Cells::default();
    let all: Vec<_> = (0..BLOCK + 2)
        .map(|x| cells.put(&birth(x as f32 * 100.), Duration::ZERO))
        .collect();
    assert_eq!(cells.blocks_mut().len(), 2);
    cells.stop(all[3]);
    cells.free(all[3]);
    let new = cells.put(&birth(7.), Duration::from_secs(1));
    assert_eq!(new, all[3]);
    assert_eq!(cells.blocks_mut().len(), 2);
    assert_eq!(shown(&mut cells, new, 3), 9.);
    for (x, cell) in all.iter().enumerate().filter(|(x, _)| *x != 3) {
        assert_eq!(shown(&mut cells, *cell, 3), x as f32 * 100. + 3.);
    }
}

#[test]
fn one_particle_is_the_same_among_others_and_alone() {
    let mut cells = Cells::default();
    let cells_of: Vec<_> = (0..5)
        .map(|x| cells.put(&birth(x as f32), Duration::ZERO))
        .collect();
    let alone = cells.repeat::<8>(cells_of[4]).at(
        &law(),
        None,
        [0, 1, 2, 3, 4, 5, 6, 7].map(|s| s * SECOND),
    );
    assert_eq!(alone.position[0], [4., 5., 6., 7., 8., 9., 10., 11.]);
}

#[test]
fn ages_split_into_steps_and_the_rest_without_losing_time() {
    for age in [
        0,
        1,
        8_333_333,
        8_333_334,
        16_666_667,
        SECOND,
        3600 * SECOND - 1,
    ] {
        let ages = Ages::new([age]);
        let whole = u128::from(age) * u128::from(STEPS_PER_SECOND);
        assert_eq!(u128::from(ages.step[0]), whole / u128::from(SECOND));
        let rest = (whole % u128::from(SECOND)) as f64 / 120e9;
        assert!((f64::from(ages.rest[0]) - rest).abs() < 1e-9, "{age}");
    }
    assert_eq!(steps(u64::MAX), u32::MAX);
}
