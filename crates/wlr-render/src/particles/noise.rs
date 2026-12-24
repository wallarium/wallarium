//! The curl of three Perlin fields: the approximation of the noise that drives
//! turbulence (not Wallpaper Engine's own, whose source is not public).
use super::math::{floor, select};
use noise::permutationtable::{NoiseHasher, PermutationTable};

/// Lattice offsets of the second and the third of the three fields that make up
/// the curl's vector potential: one Perlin source at far-apart, mutually
/// incommensurate shifts gives practically decorrelated fields. Values are
/// arbitrary within the 256 period.
const SECOND: [f32; 3] = [47.31, 181.97, 23.53];
const THIRD: [f32; 3] = [139.83, 61.29, 211.07];

/// The 12 edge directions of a cube, four of them twice, as in noise-rs 0.9.
const DIRECTIONS: [[i32; 3]; 16] = [
    [1, 1, 0],
    [-1, 1, 0],
    [1, -1, 0],
    [-1, -1, 0],
    [1, 0, 1],
    [-1, 0, 1],
    [1, 0, -1],
    [-1, 0, -1],
    [0, 1, 1],
    [0, -1, 1],
    [0, 1, -1],
    [0, -1, -1],
    [1, 1, 0],
    [-1, 1, 0],
    [0, -1, 1],
    [0, -1, -1],
];

/// Value at which noise-rs, which scales the noise by 2/sqrt(3), cuts it off.
const CUT: f32 = 0.866_025_4;

#[derive(Debug)]
pub(super) struct Noise {
    permutation: [u32; 256],
    /// Direction of a lattice point by its last hash: two signed bits per axis.
    directions: [u32; 256],
}

/// Value of a field and its three slopes.
type Sample = [f32; 4];

/// Weight and slope of the blend between two lattice points.
#[derive(Clone, Copy)]
struct Ease {
    weight: f32,
    slope: f32,
}

impl Ease {
    #[inline(always)]
    fn new(t: f32) -> Self {
        let product = t * (t - 1.);
        Self {
            weight: t * t * t * (t * (t * 6. - 15.) + 10.),
            slope: product * product * 30.,
        }
    }

    #[inline(always)]
    fn between(self, low: f32, high: f32) -> f32 {
        low + (high - low) * self.weight
    }

    #[inline(always)]
    fn blend(self, low: Sample, high: Sample, axis: usize) -> Sample {
        let mut mixed = [
            self.between(low[0], high[0]),
            self.between(low[1], high[1]),
            self.between(low[2], high[2]),
            self.between(low[3], high[3]),
        ];
        mixed[axis + 1] += (high[0] - low[0]) * self.slope;
        mixed
    }
}

impl Noise {
    pub fn new() -> Self {
        let table = PermutationTable::new(0);
        let permutation: [usize; 256] = std::array::from_fn(|at| table.hash(&[at as isize]));
        Self {
            permutation: permutation.map(|hash| hash as u32),
            directions: permutation.map(|hash| {
                DIRECTIONS[hash & 15]
                    .iter()
                    .rev()
                    .fold(0, |packed, &axis| packed << 2 | (axis & 3) as u32)
            }),
        }
    }

    #[inline(always)]
    fn hash(&self, at: u32) -> u32 {
        self.permutation[(at & 255) as usize]
    }

    #[inline(always)]
    fn corner(&self, hash: u32, from: [f32; 3]) -> Sample {
        let packed = self.directions[(hash & 255) as usize];
        let x = ((packed << 30) as i32 >> 30) as f32;
        let y = ((packed << 28) as i32 >> 30) as f32;
        let z = ((packed << 26) as i32 >> 30) as f32;
        [from[0] * x + from[1] * y + from[2] * z, x, y, z]
    }

    /// The edge along Z at one hash of X and Y.
    #[inline(always)]
    fn edge(&self, hash: u32, z: [u32; 2], from: [f32; 3], ease: Ease) -> Sample {
        let column = self.hash(hash);
        let low = self.corner(column ^ z[0], from);
        let high = self.corner(column ^ z[1], [from[0], from[1], from[2] - 1.]);
        ease.blend(low, high, 2)
    }

    #[inline(always)]
    fn field(&self, point: [f32; 3]) -> Sample {
        let (_, cell_x, x) = floor(point[0]);
        let (_, cell_y, y) = floor(point[1]);
        let (_, cell_z, z) = floor(point[2]);
        let (ease_x, ease_y, ease_z) = (Ease::new(x), Ease::new(y), Ease::new(z));
        let near = self.hash(cell_x);
        let far = self.hash(cell_x.wrapping_add(1));
        let (low, high) = (cell_y & 255, cell_y.wrapping_add(1) & 255);
        let zs = [cell_z & 255, cell_z.wrapping_add(1) & 255];
        let left = ease_y.blend(
            self.edge(near ^ low, zs, [x, y, z], ease_z),
            self.edge(near ^ high, zs, [x, y - 1., z], ease_z),
            1,
        );
        let right = ease_y.blend(
            self.edge(far ^ low, zs, [x - 1., y, z], ease_z),
            self.edge(far ^ high, zs, [x - 1., y - 1., z], ease_z),
            1,
        );
        let [value, x, y, z] = ease_x.blend(left, right, 0);
        // Beyond the cut there is no slope left.
        let inside = value.abs() < CUT;
        [
            value,
            select(inside, x, 0.),
            select(inside, y, 0.),
            select(inside, z, 0.),
        ]
    }

    /// The lattice repeats every 256 units.
    #[inline(always)]
    pub fn curl(&self, [x, y, z]: [f32; 3]) -> [f32; 3] {
        let first = self.field([x, y, z]);
        let second = self.field([x + SECOND[0], y + SECOND[1], z + SECOND[2]]);
        let third = self.field([x + THIRD[0], y + THIRD[1], z + THIRD[2]]);
        [
            third[2] - second[3],
            first[3] - third[1],
            second[1] - first[2],
        ]
    }
}
