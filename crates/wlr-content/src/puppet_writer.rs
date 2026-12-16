//! Synthetic MDL puppet files for tests of the parser and of the hosts that
//! load scenes with puppets.

/// Position, bone indices, weights, UV.
pub(crate) type RawVertex = ([f32; 3], [u32; 4], [f32; 4], [f32; 2]);
/// Translation, Euler angles, scale.
pub(crate) type RawKey = ([f32; 3], [f32; 3], [f32; 3]);

/// Synthetic MDL writer covering the layouts observed in the wild.
pub struct Mdl {
    pub(crate) version: u32,
    pub(crate) flag: i32,
    pub(crate) alternative: bool,
    pub(crate) vertices: Vec<RawVertex>,
    pub(crate) triangles: Vec<[u16; 3]>,
    pub(crate) second_positions: bool,
    /// (id, start, count) in indices. Defaults to one range for the whole mesh.
    pub(crate) ranges: Option<Vec<(u32, u32, u32)>>,
    /// (parent, column-major 4x4)
    pub(crate) bones: Vec<(u32, [f32; 16])>,
    /// Simulation settings JSON by bone index; other bones get `{"a":null}`.
    pub(crate) simulations: Vec<(usize, String)>,
    pub(crate) skeleton_version: u32,
    pub(crate) mdat: bool,
    pub(crate) animation_version: u32,
    pub(crate) animations: Vec<Clip>,
}

pub(crate) struct Clip {
    pub(crate) id: i32,
    pub(crate) mode: &'static str,
    pub(crate) fps: f32,
    pub(crate) length: i32,
    /// Per bone: keys of (translation, euler, scale).
    pub(crate) tracks: Vec<Vec<RawKey>>,
}

pub(crate) fn translation(x: f32, y: f32) -> [f32; 16] {
    let mut m = [0.0; 16];
    m[0] = 1.0;
    m[5] = 1.0;
    m[10] = 1.0;
    m[15] = 1.0;
    m[12] = x;
    m[13] = y;
    m
}

pub(crate) fn key(x: f32, y: f32, angle: f32) -> RawKey {
    ([x, y, 0.0], [0.0, 0.0, angle], [1.0; 3])
}

impl Mdl {
    /// Two bones: root at (0,0) and a child at (10,0). Vertex 0 follows the
    /// root, vertex 1 the child, vertex 2 is split between both.
    pub fn two_bones() -> Self {
        Self {
            version: 16,
            flag: 0x0180_0009,
            alternative: false,
            vertices: vec![
                (
                    [0.0, 0.0, 0.0],
                    [0, 0, 0, 0],
                    [1.0, 0.0, 0.0, 0.0],
                    [0.5, 0.5],
                ),
                (
                    [10.0, 0.0, 0.0],
                    [1, 0, 0, 0],
                    [1.0, 0.0, 0.0, 0.0],
                    [1.0, 0.5],
                ),
                (
                    [5.0, 2.0, 0.0],
                    [0, 1, 0, 0],
                    [0.5, 0.5, 0.0, 0.0],
                    [0.75, 0.4],
                ),
            ],
            triangles: vec![[0, 1, 2]],
            second_positions: true,
            ranges: None,
            bones: vec![
                (u32::MAX, translation(0.0, 0.0)),
                (0, translation(10.0, 0.0)),
            ],
            simulations: Vec::new(),
            skeleton_version: 1,
            mdat: false,
            animation_version: 1,
            animations: Vec::new(),
        }
    }

    /// Clip 7 moves the child from (10,0) to (10,20) over 2 frames at 1 fps,
    /// with a closing key back at the start.
    pub fn with_clip(mut self, mode: &'static str) -> Self {
        self.animations.push(Clip {
            id: 7,
            mode,
            fps: 1.0,
            length: 2,
            tracks: vec![
                vec![key(0.0, 0.0, 0.0); 3],
                vec![
                    key(10.0, 0.0, 0.0),
                    key(10.0, 20.0, 0.0),
                    key(10.0, 0.0, 0.0),
                ],
            ],
        });
        self
    }

    /// Writes `json` as the simulation settings of bone `bone`.
    pub fn with_simulation(mut self, bone: usize, json: &str) -> Self {
        self.simulations.push((bone, json.to_owned()));
        self
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut b = Vec::new();
        let string = |b: &mut Vec<u8>, s: &str| {
            b.extend_from_slice(s.as_bytes());
            b.push(0);
        };
        string(&mut b, &format!("MDLV{:04}", self.version));
        b.extend_from_slice(&self.flag.to_le_bytes());
        b.extend_from_slice(&1i32.to_le_bytes());
        b.extend_from_slice(&1i32.to_le_bytes());
        string(&mut b, "materials/x.json");
        b.extend_from_slice(&0u32.to_le_bytes());
        let stride = if self.alternative { 80 } else { 52 };
        if self.alternative {
            b.extend_from_slice(&0u32.to_le_bytes());
            b.extend_from_slice(&5u32.to_le_bytes());
            b.extend_from_slice(&0x0180_000Fu32.to_le_bytes());
        }
        b.extend_from_slice(&((self.vertices.len() * stride) as u32).to_le_bytes());
        for (p, i, w, uv) in &self.vertices {
            p.iter().for_each(|v| b.extend_from_slice(&v.to_le_bytes()));
            if self.alternative {
                b.extend_from_slice(&[0xAB; 28]);
            }
            i.iter().for_each(|v| b.extend_from_slice(&v.to_le_bytes()));
            w.iter().for_each(|v| b.extend_from_slice(&v.to_le_bytes()));
            uv.iter()
                .for_each(|v| b.extend_from_slice(&v.to_le_bytes()));
        }
        b.extend_from_slice(&((self.triangles.len() * 6) as u32).to_le_bytes());
        self.triangles
            .iter()
            .flatten()
            .for_each(|v| b.extend_from_slice(&v.to_le_bytes()));
        if self.version >= 23 {
            self.write_mesh_trailer(&mut b);
        }
        string(&mut b, &format!("MDLS{:04}", self.skeleton_version));
        let end_at = b.len();
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&(self.bones.len() as u16).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        for (index, (parent, m)) in self.bones.iter().enumerate() {
            string(&mut b, "");
            b.extend_from_slice(&1i32.to_le_bytes());
            b.extend_from_slice(&parent.to_le_bytes());
            b.extend_from_slice(&64u32.to_le_bytes());
            m.iter().for_each(|v| b.extend_from_slice(&v.to_le_bytes()));
            let simulation = self
                .simulations
                .iter()
                .rfind(|(bone, _)| *bone == index)
                .map_or("{\"a\":null}", |(_, json)| json);
            string(&mut b, simulation);
        }
        if self.skeleton_version > 1 {
            // Opaque version-2 blocks, skipped through the end offset.
            b.extend_from_slice(&[0, 0, 1]);
            b.extend_from_slice(&vec![0x5A; self.bones.len() * 64]);
            b.extend_from_slice(&[0; 9]);
        }
        let end = b.len() as u32;
        b[end_at..end_at + 4].copy_from_slice(&end.to_le_bytes());
        if self.mdat {
            b.extend_from_slice(&[0, 0]);
            string(&mut b, "MDAT0001");
            b.extend_from_slice(&0u32.to_le_bytes());
            b.extend_from_slice(&1u16.to_le_bytes());
            b.extend_from_slice(&0u16.to_le_bytes());
            string(&mut b, "attachment");
            b.extend_from_slice(&[0x11; 64]);
        }
        string(&mut b, &format!("MDLA{:04}", self.animation_version));
        if self.animation_version == 0 {
            return b;
        }
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&(self.animations.len() as u32).to_le_bytes());
        for clip in &self.animations {
            b.extend_from_slice(&[0; 8]); // zero padding before the id
            b.extend_from_slice(&clip.id.to_le_bytes());
            b.extend_from_slice(&0i32.to_le_bytes());
            string(&mut b, "");
            string(&mut b, "Clip");
            string(&mut b, clip.mode);
            b.extend_from_slice(&clip.fps.to_le_bytes());
            b.extend_from_slice(&clip.length.to_le_bytes());
            b.extend_from_slice(&0i32.to_le_bytes());
            b.extend_from_slice(&(clip.tracks.len() as u32).to_le_bytes());
            for track in &clip.tracks {
                b.extend_from_slice(&0i32.to_le_bytes());
                b.extend_from_slice(&((track.len() * 36) as u32).to_le_bytes());
                for (t, a, s) in track {
                    t.iter()
                        .chain(a)
                        .chain(s)
                        .for_each(|v| b.extend_from_slice(&v.to_le_bytes()));
                }
            }
            if self.alternative {
                b.extend_from_slice(&[0, 0]);
            } else if self.animation_version == 3 {
                b.push(0);
            } else {
                b.extend_from_slice(&1u32.to_le_bytes());
                b.extend_from_slice(&1.0f32.to_le_bytes());
                string(&mut b, "{\"frame\":1,\"name\":\"event\"}");
            }
        }
        b
    }

    fn write_mesh_trailer(&self, b: &mut Vec<u8>) {
        b.push(u8::from(self.second_positions));
        if self.second_positions {
            b.extend_from_slice(&1u32.to_le_bytes());
            let len = self.vertices.len() * 12;
            b.extend_from_slice(&(len as u32).to_le_bytes());
            b.resize(b.len() + len, 0);
        }
        let all_indices = [(0, 0, (self.triangles.len() * 3) as u32)];
        let ranges = self.ranges.as_deref().unwrap_or(&all_indices);
        b.push(1);
        b.extend_from_slice(&((ranges.len() * 16) as u32).to_le_bytes());
        for &(id, start, count) in ranges {
            for value in [id, 0, start, count] {
                b.extend_from_slice(&value.to_le_bytes());
            }
        }
        b.extend_from_slice(&0u32.to_le_bytes());
    }
}
