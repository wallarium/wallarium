//! Rope and ropetrail ribbons, drawn as velocity-stretched sprite segments.
//!
//! A segment instance reuses the SpriteTrail vertex path: its center is the
//! segment midpoint, `velocity / width` is the segment vector, and the uniform
//! trail profile `(1 / texture ratio, 0, unbounded)` makes the stretched quad
//! span exactly the segment. Texture U runs across the ribbon, V along it.
//! Port policy: the ribbon is centered on the path with width `2 * size`
//! (WE's rope shader offsets it to one side); joints are not mitred.
use super::*;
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
fn segment(a: Point, b: Point, v: [f32; 2], worldspace: bool) -> Option<Instance> {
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
        rotation: [0.; 4],
        uv_origin_x: [0., v[1], 1., 0.],
        uv_y: [0., v[0] - v[1], 0., 0.],
        uv_next: [0.; 4],
        uv_next_basis: [0.; 4],
        velocity: [
            (delta[0] / f64::from(width)) as f32,
            (delta[1] / f64::from(width)) as f32,
            (delta[2] / f64::from(width)) as f32,
            0.,
        ],
        birth_model: if worldspace {
            worldspace::IDENTITY
        } else {
            [[0.; 4]; 4]
        },
    })
}

/// Ribbon point in the instance's axes: system-local or centered scene.
fn rope_point(instance: &Instance) -> Point {
    Point {
        position: std::array::from_fn(|axis| f64::from(instance.position_size[axis])),
        size: instance.position_size[3],
        color: instance.color,
    }
}

impl Simulation {
    pub(super) fn rope_snapshot(
        &mut self,
        rope: ParticleRope,
        particles: Snapshot,
        work: &mut usize,
    ) -> Result<Snapshot, RenderError> {
        let worldspace = self.worldspace.is_some();
        let mut result = std::mem::take(&mut self.rope_spare).cleared();
        match rope {
            ParticleRope::Chain { subdivision } => {
                let points: Vec<_> = particles.instances.iter().map(rope_point).collect();
                if points.len() < 2 {
                    self.rope_spare = particles;
                    return Ok(result);
                }
                // Upstream: Catmull-Rom through birth-ordered particles, oldest
                // first; V runs from 1 at the oldest to 0 at the newest point.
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
                spline.push(*points.last().expect("at least two rope points"));
                let total = (spline.len() - 1) as f32;
                for (index, pair) in spline.windows(2).enumerate() {
                    let v = [1. - index as f32 / total, 1. - (index + 1) as f32 / total];
                    result
                        .instances
                        .extend(segment(pair[0], pair[1], v, worldspace));
                }
            }
            ParticleRope::Trail { length, segments } => {
                // Each particle's own path over its last `length` seconds, from
                // the analytic state at earlier ages; V is 0 at the head.
                let history = Duration::from_secs_f32(length);
                for (instance, &(birth, born, age)) in
                    particles.instances.iter().zip(&particles.sources)
                {
                    let mut previous = rope_point(instance);
                    for step in 1..=segments {
                        charge(work, 1)?;
                        let back = history.mul_f64(f64::from(step) / f64::from(segments));
                        // The trail never extends before birth: it ends at the spawn point.
                        let reached_birth = back >= age;
                        let earlier = age.saturating_sub(back);
                        let Some(sample) = self.sample_state(birth, born, earlier, false, work)?
                        else {
                            break;
                        };
                        let point = rope_point(&sample);
                        let v = [
                            (step - 1) as f32 / segments as f32,
                            step as f32 / segments as f32,
                        ];
                        result
                            .instances
                            .extend(segment(previous, point, v, worldspace));
                        previous = point;
                        if reached_birth {
                            break;
                        }
                    }
                }
            }
        }
        // The particle buffers serve the next rope rebuild; the segment
        // buffers return through `recycle` as the next particle snapshot.
        self.rope_spare = particles;
        Ok(result)
    }
}
