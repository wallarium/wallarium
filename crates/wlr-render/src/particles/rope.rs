//! Rope and ropetrail ribbons, drawn as velocity-stretched sprite segments.
//!
//! A segment instance reuses the SpriteTrail vertex path: its center is the
//! segment midpoint, `velocity / width` is the segment vector, and the uniform
//! trail profile `(1 / texture ratio, 0, unbounded)` makes the stretched quad
//! span exactly the segment. Texture U runs across the ribbon, V along it.
//! Port policy: the ribbon is centered on the path with width `2 * size`
//! (WE's rope shader offsets it to one side); joints are not mitred.
use super::{Instance, RenderError, charge, law::Poses, simulation::Simulation};
use std::time::Duration;
use wlr_content::ParticleRope;

#[derive(Debug, Clone, Copy)]
struct Point {
    position: [f64; 3],
    size: f32,
    color: [f32; 4],
}

pub(super) fn rope_is_valid(rope: ParticleRope, capacity: u32) -> bool {
    let shape = match rope {
        ParticleRope::Chain { subdivision } => subdivision <= ParticleRope::MAX_SUBDIVISION,
        ParticleRope::Trail { length, segments } => {
            length.is_finite()
                && length > 0.
                && length <= 10.
                && (1..=ParticleRope::MAX_TRAIL_SEGMENTS).contains(&segments)
        }
    };
    shape && rope.segments(capacity) <= ParticleRope::MAX_SEGMENTS
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn catmull_rom(p0: [f64; 3], p1: [f64; 3], p2: [f64; 3], p3: [f64; 3], t: f64) -> [f64; 3] {
    let (t2, t3) = (t * t, t * t * t);
    std::array::from_fn(|axis| {
        0.5 * (2. * p1[axis]
            + (-p0[axis] + p2[axis]) * t
            + (2. * p0[axis] - 5. * p1[axis] + 4. * p2[axis] - p3[axis]) * t2
            + (-p0[axis] + 3. * p1[axis] - 3. * p2[axis] + p3[axis]) * t3)
    })
}

/// One ribbon quad from `a` (texture V `v[0]`) to `b` (texture V `v[1]`).
fn segment(a: Point, b: Point, v: [f32; 2]) -> Option<Instance> {
    let width = a.size + b.size;
    if width.is_nan() || width <= 0. {
        return None;
    }
    let center: [f64; 3] = std::array::from_fn(|axis| (a.position[axis] + b.position[axis]) * 0.5);
    let delta: [f64; 3] = std::array::from_fn(|axis| b.position[axis] - a.position[axis]);
    // Quad corner uv.y = 0 lies at center + delta/2 (= b), uv.y = 1 at a.
    Some(Instance {
        position_size: [center[0] as f32, center[1] as f32, center[2] as f32, width],
        color: std::array::from_fn(|channel| (a.color[channel] + b.color[channel]) * 0.5),
        uv_origin_x: [0., v[1], 1., 0.],
        uv_y: [0., v[0] - v[1], 0., 0.],
        velocity: [
            (delta[0] / f64::from(width)) as f32,
            (delta[1] / f64::from(width)) as f32,
            (delta[2] / f64::from(width)) as f32,
            0.,
        ],
        ..Instance::EMPTY
    })
}

impl Point {
    /// Ribbon point in the axes of the particles: system-local or centered scene.
    fn new<const N: usize>(poses: &Poses<N>, lane: usize) -> Self {
        let [r, g, b] = poses.color.map(|channel| channel[lane]);
        Self {
            position: poses.position.map(|axis| f64::from(axis[lane])),
            size: poses.size[lane],
            color: [r, g, b, poses.alpha[lane]],
        }
    }
}

/// Upstream: Catmull-Rom through birth-ordered particles, oldest first; V runs
/// from 1 at the oldest to 0 at the newest point.
fn chain(points: &[Point], subdivision: u32, segments: &mut Vec<Instance>) {
    let Some(last) = points.last().filter(|_| points.len() > 1) else {
        return;
    };
    let steps = subdivision.max(1);
    let mut spline = Vec::with_capacity((points.len() - 1) * steps as usize + 1);
    for index in 0..points.len() - 1 {
        let (p1, p2) = (points[index], points[index + 1]);
        let p0 = if index > 0 { points[index - 1] } else { p1 };
        let p3 = points.get(index + 2).copied().unwrap_or(p2);
        for step in 0..steps {
            let t = step as f32 / steps as f32;
            spline.push(Point {
                position: catmull_rom(
                    p0.position,
                    p1.position,
                    p2.position,
                    p3.position,
                    f64::from(t),
                ),
                size: lerp(p1.size, p2.size, t),
                color: std::array::from_fn(|c| lerp(p1.color[c], p2.color[c], t)),
            });
        }
    }
    spline.push(*last);
    let total = (spline.len() - 1) as f32;
    for (index, pair) in spline.windows(2).enumerate() {
        let v = [1. - index as f32 / total, 1. - (index + 1) as f32 / total];
        segments.extend(segment(pair[0], pair[1], v));
    }
}

/// Points of a trail computed at once.
const POINTS: usize = 8;

impl Simulation {
    pub(super) fn ribbon(
        &self,
        rope: ParticleRope,
        now: Duration,
        work: &mut usize,
        segments: &mut Vec<Instance>,
    ) -> Result<(), RenderError> {
        match rope {
            ParticleRope::Chain { subdivision } => {
                let points: Vec<_> = self
                    .living()
                    .map(|(_, poses, lane)| Point::new(poses, lane))
                    .collect();
                chain(&points, subdivision, segments);
                Ok(())
            }
            ParticleRope::Trail {
                length,
                segments: count,
            } => self.trails(length, count, now, work, segments),
        }
    }

    /// Each particle's own path over its last `length` seconds, from the law at
    /// earlier ages; V is 0 at the head.
    fn trails(
        &self,
        length: f32,
        count: u32,
        now: Duration,
        work: &mut usize,
        segments: &mut Vec<Instance>,
    ) -> Result<(), RenderError> {
        let history = Duration::from_secs_f32(length);
        let back = |step: u32| history.mul_f64(f64::from(step) / f64::from(count));
        for (life, poses, lane) in self.living() {
            let age = now.saturating_sub(life.born);
            // The trail never extends before birth: it ends at the spawn point.
            let last = (1..count).find(|step| back(*step) >= age).unwrap_or(count);
            charge(work, last as usize)?;
            let mut previous = Point::new(poses, lane);
            let mut first = 1;
            while first <= last {
                let ages: [Duration; POINTS] =
                    std::array::from_fn(|i| age.saturating_sub(back((first + i as u32).min(last))));
                let earlier = self.poses_at(life, ages, work)?;
                for (at, step) in (first..=last).take(POINTS).enumerate() {
                    let point = Point::new(&earlier, at);
                    let v = [(step - 1) as f32, step as f32].map(|v| v / count as f32);
                    segments.extend(segment(previous, point, v));
                    previous = point;
                }
                first += POINTS as u32;
            }
        }
        Ok(())
    }
}
