//! Where the living particles are kept: each has a cell for life, and a block of
//! cells is computed at once.
use super::{
    birth::Birth,
    law::{Ages, Births, Forces, Law, Motion, Poses, STEPS_PER_SECOND, Track},
    math::{column, put},
};
use std::{cmp::Reverse, collections::BinaryHeap, time::Duration};

/// Cells of a block: enough for SIMD code, few enough for a small system.
pub(super) const BLOCK: usize = 32;
const SECOND: u64 = 1_000_000_000;

/// Time on the clock of a system; 584 years fit.
pub(super) fn nanos(time: Duration) -> u64 {
    u64::try_from(time.as_nanos()).unwrap_or(u64::MAX)
}

/// Whole steps a particle of this age has taken.
pub(super) fn steps(age: u64) -> u32 {
    // Split, so that no age overflows.
    let of = u64::from(STEPS_PER_SECOND);
    let steps = age / SECOND * of + age % SECOND * of / SECOND;
    u32::try_from(steps).unwrap_or(u32::MAX)
}

impl<const N: usize> Ages<N> {
    pub fn new(ages: [u64; N]) -> Self {
        let of = u64::from(STEPS_PER_SECOND);
        Self {
            age: ages.map(|age| age as f32 / SECOND as f32),
            step: ages.map(steps),
            rest: ages.map(|age| (age % SECOND * of % SECOND) as f32 / (SECOND * of) as f32),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Block<const N: usize> {
    births: Births<N>,
    track: Track<N>,
    born: [u64; N],
    /// Draw of the atlas frame.
    frame: [f32; N],
    alive: [bool; N],
}

impl<const N: usize> Block<N> {
    const EMPTY: Self = Self {
        births: Births::EMPTY,
        track: Track {
            motion: Motion::ZERO,
            force: [[0.; N]; 3],
            step: [0; N],
        },
        born: [0; N],
        frame: [0.; N],
        alive: [false; N],
    };

    fn set(&mut self, lane: usize, birth: &Birth, born: u64) {
        self.births.set(lane, birth);
        self.born[lane] = born;
        self.frame[lane] = birth.frame;
        self.alive[lane] = true;
        self.start(lane);
    }

    /// Puts a particle back to its birth.
    fn start(&mut self, lane: usize) {
        let start = &self.births.start;
        let track = &mut self.track.motion;
        put(&mut track.position, lane, column(&start.position, lane));
        put(&mut track.velocity, lane, column(&start.velocity, lane));
        put(&mut self.track.force, lane, [0.; 3]);
        self.track.step[lane] = 0;
    }

    /// The same particle in every cell, as it was born.
    pub fn alone(birth: &Birth) -> Self {
        let mut block = Self::EMPTY;
        for lane in 0..N {
            block.set(lane, birth, 0);
        }
        block
    }

    /// The particle of one cell in every cell of a new block, where its last step
    /// left it.
    fn repeat<const M: usize>(&self, lane: usize) -> Block<M> {
        let mut block = Block::<M>::alone(&self.births.get(lane, self.frame[lane]));
        let motion = &self.track.motion;
        for to in 0..M {
            let track = &mut block.track.motion;
            put(&mut track.position, to, column(&motion.position, lane));
            put(&mut track.velocity, to, column(&motion.velocity, lane));
            put(&mut block.track.force, to, column(&self.track.force, lane));
        }
        block.track.step = [self.track.step[lane]; M];
        block
    }

    pub fn is_empty(&self) -> bool {
        self.alive == [false; N]
    }

    /// Takes the living to `now` and shows them there.
    pub fn advance(&mut self, law: &Law, forces: Option<&Forces>, now: u64) -> Poses<N> {
        let ages = Ages::new(std::array::from_fn(|lane| {
            if self.alive[lane] {
                now.saturating_sub(self.born[lane])
            } else {
                0
            }
        }));
        self.show(law, forces, &ages)
    }

    /// Everybody at an age of its own, for a block of one particle. A step back
    /// starts from the birth.
    pub fn at(mut self, law: &Law, forces: Option<&Forces>, ages: [u64; N]) -> Poses<N> {
        let ages = Ages::new(ages);
        for lane in 0..N {
            if ages.step[lane] < self.track.step[lane] {
                self.start(lane);
            }
        }
        self.show(law, forces, &ages)
    }

    /// Steps it takes to get to `ages`, one for the rest included.
    pub fn steps_to(&self, ages: [u64; N]) -> usize {
        ages.into_iter()
            .zip(self.track.step)
            .map(|(age, taken)| {
                let step = steps(age);
                step.checked_sub(taken).unwrap_or(step) as usize + 1
            })
            .sum()
    }

    fn show(&mut self, law: &Law, forces: Option<&Forces>, ages: &Ages<N>) -> Poses<N> {
        let motion = match forces {
            Some(forces) => {
                law.advance(forces, &self.births, &mut self.track, ages);
                law.between(forces, &self.births, &self.track, ages)
            }
            None => law.free(&self.births, ages),
        };
        law.poses(&self.births, &motion, &ages.age)
    }
}

/// Number of a cell among those of all blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Cell(u32);

impl Cell {
    pub fn block(self) -> usize {
        self.0 as usize / BLOCK
    }
    pub fn lane(self) -> usize {
        self.0 as usize % BLOCK
    }
}

#[derive(Debug, Default)]
pub(super) struct Cells {
    blocks: Vec<Block<BLOCK>>,
    /// The lowest goes first, so that few blocks hold few particles.
    free: BinaryHeap<Reverse<u32>>,
    used: u32,
}

impl Cells {
    pub const BYTES_EACH: u64 = (size_of::<Block<BLOCK>>() / BLOCK + size_of::<Cell>()) as u64;

    pub fn clear(&mut self) {
        self.blocks.clear();
        self.free.clear();
        self.used = 0;
    }

    pub fn put(&mut self, birth: &Birth, born: Duration) -> Cell {
        let cell = Cell(self.free.pop().map_or(self.used, |Reverse(cell)| cell));
        self.used = self.used.max(cell.0 + 1);
        if cell.block() == self.blocks.len() {
            self.blocks.push(Block::EMPTY);
        }
        self.blocks[cell.block()].set(cell.lane(), birth, nanos(born));
        cell
    }

    /// Stops a particle where its last step left it.
    pub fn stop(&mut self, cell: Cell) {
        self.blocks[cell.block()].alive[cell.lane()] = false;
    }

    /// Gives the cell of a stopped particle to the next one born.
    pub fn free(&mut self, cell: Cell) {
        self.free.push(Reverse(cell.0));
    }

    pub fn blocks_mut(&mut self) -> &mut [Block<BLOCK>] {
        &mut self.blocks
    }

    pub fn repeat<const N: usize>(&self, cell: Cell) -> Block<N> {
        self.blocks[cell.block()].repeat(cell.lane())
    }

    /// Lifetime in seconds and the draw of the atlas frame.
    pub fn frame_draws(&self, cell: Cell) -> (f32, f32) {
        let block = &self.blocks[cell.block()];
        (block.births.lifetime[cell.lane()], block.frame[cell.lane()])
    }
}

#[cfg(test)]
#[path = "cells_tests.rs"]
mod tests;
