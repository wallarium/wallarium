use super::writer::{Clip, Mdl, key, translation};
use super::*;

impl Mdl {
    fn model(&self) -> Arc<PuppetModel> {
        match parse_puppet("test.mdl", &self.bytes()).expect("valid synthetic puppet") {
            PuppetParse::Model(model) => Arc::new(model),
            PuppetParse::NoSkeleton => panic!("synthetic puppet has bones"),
        }
    }
}

fn puppet(model: Arc<PuppetModel>, layers: &[(f32, f32, bool)]) -> ImagePuppet {
    let layers = layers
        .iter()
        .map(|&(rate, blend, additive)| PuppetLayer {
            animation: 0,
            rate,
            blend,
            additive,
        })
        .collect();
    ImagePuppet::new(model, layers)
}

fn skinned(puppet: &ImagePuppet, seconds: f64) -> Vec<[f32; 2]> {
    let mut out = Vec::new();
    puppet.skin(seconds, &mut PoseScratch::default(), &mut out);
    out
}

fn assert_close(actual: [f32; 2], expected: [f32; 2]) {
    assert!(
        (actual[0] - expected[0]).abs() < 1e-3 && (actual[1] - expected[1]).abs() < 1e-3,
        "{actual:?} != {expected:?}"
    );
}

#[test]
fn parses_standard_layout_skeleton_and_clip() {
    let model = Mdl::two_bones().with_clip("loop").model();
    assert_eq!(model.vertices().len(), 3);
    assert_eq!(model.triangles(), &[[0, 1, 2]]);
    assert_eq!(model.bone_count(), 2);
    assert_eq!(model.vertices()[2].bones, [0, 1, 0, 0]);
    assert_eq!(model.vertices()[1].uv, [1.0, 0.5]);
    let clip = &model.animations()[0];
    assert_eq!(
        (clip.id(), clip.name(), clip.mode()),
        (7, "Clip", PlayMode::Loop)
    );
    assert_eq!(clip.duration(), 2.0);
    assert_eq!(model.animation_index(7), Some(0));
    assert_eq!(model.animation_index(8), None);
}

#[test]
fn parses_alternative_layout_version_two_skeleton_mdat_and_version_three_clips() {
    let mut mdl = Mdl::two_bones().with_clip("mirror");
    mdl.alternative = true;
    mdl.skeleton_version = 2;
    mdl.mdat = true;
    mdl.animation_version = 3;
    let model = mdl.model();
    assert_eq!(model.vertices()[1].position, [10.0, 0.0, 0.0]);
    assert_eq!(model.vertices()[1].bones, [1, 0, 0, 0]);
    assert_eq!(model.animations()[0].mode(), PlayMode::Mirror);

    let mut mdl = Mdl::two_bones().with_clip("single");
    mdl.animation_version = 3;
    mdl.skeleton_version = 2;
    assert_eq!(mdl.model().animations()[0].mode(), PlayMode::Single);
}

#[test]
fn incomplete_or_boneless_puppets_have_no_skeleton() {
    let mut mdl = Mdl::two_bones();
    mdl.flag = 9;
    assert!(matches!(
        parse_puppet("a.mdl", &mdl.bytes()),
        Ok(PuppetParse::NoSkeleton)
    ));
    let mut mdl = Mdl::two_bones();
    mdl.bones.clear();
    mdl.vertices.iter_mut().for_each(|v| v.1 = [0; 4]);
    assert!(matches!(
        parse_puppet("a.mdl", &mdl.bytes()),
        Ok(PuppetParse::NoSkeleton)
    ));
}

#[test]
fn clips_are_optional() {
    let mut mdl = Mdl::two_bones();
    mdl.animation_version = 0;
    assert!(mdl.model().animations().is_empty());
}

#[test]
fn parses_version_23_mesh_trailer() {
    for (second_positions, alternative) in [(true, true), (false, false)] {
        let mut mdl = Mdl::two_bones().with_clip("loop");
        mdl.alternative = alternative;
        mdl.skeleton_version = 4;
        mdl.triangles.push([2, 1, 0]);
        mdl.ranges = Some(vec![(22, 0, 3), (2, 3, 3)]);
        let v16 = mdl.model();

        mdl.version = 23;
        mdl.second_positions = second_positions;
        let v23 = mdl.model();
        assert_eq!(v23.vertices(), v16.vertices());
        assert_eq!(v23.triangles(), v16.triangles());
        assert_eq!(v23.bone_count(), 2);
        assert_eq!(v23.bone_count(), v16.bone_count());
        assert_eq!(v23.animations().len(), 1);
        assert_eq!(v23.animations().len(), v16.animations().len());
        assert_eq!(v23.animation_index(7), Some(0));
        assert_eq!(v23.retained_bytes(), v16.retained_bytes());
    }
}

#[test]
fn version_23_trailer_mismatch_is_error() {
    let assert_invalid = |bytes: &[u8], field: &str| {
        let error = parse_puppet("v23.mdl", bytes).unwrap_err().to_string();
        assert!(
            error.contains("MDLV0023") && error.contains(field),
            "{field}: {error}"
        );
    };

    let mut mdl = Mdl::two_bones();
    let mesh_end = mdl
        .bytes()
        .windows(4)
        .position(|window| window == b"MDLS")
        .unwrap();
    mdl.version = 23;
    let mut bad_length = mdl.bytes();
    let len_at = mesh_end + 1 + 4; // Position flag and marker precede the length.
    bad_length[len_at..len_at + 4].copy_from_slice(&24u32.to_le_bytes());
    assert_invalid(&bad_length, "position block");

    let mut bad_flag = mdl.bytes();
    bad_flag[mesh_end] = 2;
    assert_invalid(&bad_flag, "position flag");

    mdl.ranges = Some(vec![(0, 0, 2)]);
    assert_invalid(&mdl.bytes(), "range coverage");

    mdl.ranges = Some(vec![(0, 0, 1), (1, 2, 1)]);
    assert_invalid(&mdl.bytes(), "range 1 start");
}

#[test]
fn every_truncation_is_an_error_not_a_panic() {
    let mut mdl = Mdl::two_bones().with_clip("loop");
    mdl.skeleton_version = 2;
    mdl.mdat = true;
    let mesh_end = mdl
        .bytes()
        .windows(4)
        .position(|window| window == b"MDLS")
        .unwrap();
    for version in [16, 23] {
        mdl.version = version;
        let bytes = mdl.bytes();
        let skeleton_at = bytes
            .windows(4)
            .position(|window| window == b"MDLS")
            .unwrap();
        for end in 0..bytes.len() {
            // Cut inside the trailing animation block may still find no MDLA tag
            // and parse as a model without clips; it must never panic.
            let result = parse_puppet("cut.mdl", &bytes[..end]);
            if (mesh_end..skeleton_at).contains(&end) {
                assert!(result.is_err(), "MDLV{version:04} cut at {end}: {result:?}");
            }
        }
        assert!(parse_puppet("cut.mdl", &bytes[..bytes.len() - 3]).is_err());
    }
}

#[test]
fn rejects_inconsistent_indices_and_hierarchy() {
    let mut mdl = Mdl::two_bones();
    mdl.triangles = vec![[0, 1, 3]];
    assert!(parse_puppet("a.mdl", &mdl.bytes()).is_err());

    let mut mdl = Mdl::two_bones();
    mdl.vertices[0].1 = [2, 0, 0, 0];
    assert!(parse_puppet("a.mdl", &mdl.bytes()).is_err());

    let mut mdl = Mdl::two_bones();
    mdl.bones[0].0 = 1;
    assert!(parse_puppet("a.mdl", &mdl.bytes()).is_err());

    let mut mdl = Mdl::two_bones();
    mdl.bones[1].1 = [0.0; 16];
    assert!(parse_puppet("a.mdl", &mdl.bytes()).is_err());

    let mut mdl = Mdl::two_bones();
    mdl.vertices[0].0[0] = f32::NAN;
    assert!(parse_puppet("a.mdl", &mdl.bytes()).is_err());
}

#[test]
fn bone_simulation_is_reported() {
    let model = Mdl::two_bones()
        .with_clip("loop")
        .with_simulation(0, r#"{"a":null,"s":0,"r":false,"t":true}"#)
        .with_simulation(1, r#"{"a":null,"s":0,"r":true,"t":false,"x":[1]}"#)
        .model();
    assert_eq!(
        model.skipped(),
        &[SkippedFeature::PuppetBoneSimulation {
            puppet: "test.mdl".into(),
            bones: vec![0, 1],
        }]
    );
    let plain = Mdl::two_bones().with_clip("loop").model();
    assert!(
        model.retained_bytes() > plain.retained_bytes(),
        "the record is charged"
    );
    assert_eq!(model.vertices(), plain.vertices(), "the mesh is unchanged");
}

#[test]
fn bone_without_simulation_is_not_reported() {
    for settings in [
        "",
        r#"{"a":null}"#,
        r#"{"a":null,"s":null,"r":true,"t":true}"#,
        r#"{"s":0,"r":false,"t":false}"#,
        r#"{"s":0,"r":null}"#,
    ] {
        let model = Mdl::two_bones()
            .with_clip("loop")
            .with_simulation(1, settings)
            .model();
        assert_eq!(model.skipped(), &[], "{settings}");
    }
}

#[test]
fn inverse_kinematics_is_reported() {
    let model = Mdl::two_bones()
        .with_clip("loop")
        .with_simulation(1, r#"{"s":null,"ik":true}"#)
        .model();
    assert_eq!(
        model.skipped(),
        &[SkippedFeature::PuppetInverseKinematics {
            puppet: "test.mdl".into(),
            bones: vec![1],
        }]
    );
}

#[test]
fn attachments_are_reported() {
    let mut mdl = Mdl::two_bones()
        .with_clip("loop")
        .with_simulation(0, r#"{"s":1,"r":true,"ik":true}"#);
    mdl.mdat = true;
    let model = mdl.model();
    assert_eq!(
        model.skipped(),
        &[
            SkippedFeature::PuppetBoneSimulation {
                puppet: "test.mdl".into(),
                bones: vec![0],
            },
            SkippedFeature::PuppetInverseKinematics {
                puppet: "test.mdl".into(),
                bones: vec![0],
            },
            SkippedFeature::PuppetAttachments {
                puppet: "test.mdl".into(),
                count: 1,
            },
        ]
    );
}

#[test]
fn malformed_simulation_json_is_invalid() {
    for settings in [r#"{"s":0,"r":"#, "not json", r#"{"s":0,"r":1}"#] {
        let bytes = Mdl::two_bones()
            .with_clip("loop")
            .with_simulation(1, settings)
            .bytes();
        assert!(
            matches!(
                parse_puppet("a.mdl", &bytes),
                Err(ContentError::Invalid { asset, reason })
                    if asset == "a.mdl" && reason.contains("bone 1 simulation settings")
            ),
            "{settings}"
        );
    }
}

impl Mdl {
    /// Appends `extra` empty tracks to the first clip: 8 bytes each on disk.
    pub(crate) fn with_extra_tracks(mut self, extra: usize) -> Self {
        self.animations[0]
            .tracks
            .extend(std::iter::repeat_n(Vec::new(), extra));
        self
    }
}

#[test]
fn tracks_past_the_last_bone_are_dropped() {
    let plain = Mdl::two_bones().with_clip("loop").model();
    let padded = Mdl::two_bones()
        .with_clip("loop")
        .with_extra_tracks(1000)
        .model();
    let clip = &padded.animations()[0];
    assert_eq!(clip.tracks.len(), padded.bone_count());
    assert_eq!(clip.tracks, plain.animations()[0].tracks);
    assert_eq!(padded.retained_bytes(), plain.retained_bytes());
}

#[test]
fn model_over_the_budget_is_refused_before_it_is_retained() {
    let bytes = Mdl::two_bones().with_clip("loop").bytes();
    let PuppetParse::Model(model) = parse_puppet("a.mdl", &bytes).expect("valid puppet") else {
        panic!("synthetic puppet has bones");
    };
    let need = model.retained_bytes();
    assert!(
        need > bytes.len(),
        "decoded keys and vertices outgrow the file"
    );
    assert!(matches!(
        parse_puppet_within("a.mdl", &bytes, need),
        Ok(PuppetParse::Model(m)) if m.retained_bytes() == need
    ));
    for budget in [0, need / 2, need - 1] {
        assert!(matches!(
            parse_puppet_within("a.mdl", &bytes, budget),
            Err(ContentError::Invalid { asset, reason })
                if asset == "a.mdl" && reason == "scene puppet budget exceeded"
        ));
    }
}

#[test]
fn rest_pose_without_layers_keeps_mesh_positions() {
    let model = Mdl::two_bones().with_clip("loop").model();
    let still = ImagePuppet::new(model, Vec::new());
    assert!(!still.is_animated());
    let out = skinned(&still, 5.0);
    assert_close(out[0], [0.0, 0.0]);
    assert_close(out[1], [10.0, 0.0]);
    assert_close(out[2], [5.0, 2.0]);
}

#[test]
fn loop_interpolates_keys_and_wraps() {
    let looped = puppet(
        Mdl::two_bones().with_clip("loop").model(),
        &[(1.0, 1.0, false)],
    );
    assert!(looped.is_animated());
    assert_close(skinned(&looped, 0.0)[1], [10.0, 0.0]);
    assert_close(skinned(&looped, 0.5)[1], [10.0, 10.0]);
    assert_close(skinned(&looped, 1.0)[1], [10.0, 20.0]);
    assert_close(skinned(&looped, 1.5)[1], [10.0, 10.0]);
    // 2.5 s wraps to 0.5 s.
    assert_close(skinned(&looped, 2.5)[1], [10.0, 10.0]);
    // The split vertex follows half of the child's motion.
    assert_close(skinned(&looped, 1.0)[2], [5.0, 12.0]);
    // The root vertex does not move.
    assert_close(skinned(&looped, 1.0)[0], [0.0, 0.0]);
}

#[test]
fn loop_without_closing_key_returns_to_the_first_key() {
    let mut mdl = Mdl::two_bones().with_clip("loop");
    mdl.animations[0].tracks[1].pop();
    let looped = puppet(mdl.model(), &[(1.0, 1.0, false)]);
    // Between key 1 (y=20) at 1 s and key 0 (y=0) at 2 s.
    assert_close(skinned(&looped, 1.5)[1], [10.0, 10.0]);
}

#[test]
fn mirror_plays_back_and_single_holds_the_end() {
    let mut mdl = Mdl::two_bones().with_clip("mirror");
    mdl.animations[0].tracks[1][2] = key(10.0, 40.0, 0.0);
    let model = mdl.model();
    let mirror = puppet(model.clone(), &[(1.0, 1.0, false)]);
    // Forward 0..2 s, backward 2..4 s.
    assert_close(skinned(&mirror, 1.5)[1], [10.0, 30.0]);
    assert_close(skinned(&mirror, 2.5)[1], [10.0, 30.0]);
    assert_close(skinned(&mirror, 4.0)[1], [10.0, 0.0]);

    let mut mdl = Mdl::two_bones().with_clip("single");
    mdl.animations[0].tracks[1][2] = key(10.0, 40.0, 0.0);
    let single = puppet(mdl.model(), &[(1.0, 1.0, false)]);
    assert_close(skinned(&single, 1.5)[1], [10.0, 30.0]);
    assert_close(skinned(&single, 100.0)[1], [10.0, 40.0]);
    // Backward play of a single clip holds the first key.
    let reverse = puppet(single.model().clone(), &[(-1.0, 1.0, false)]);
    assert_close(skinned(&reverse, 3.0)[1], [10.0, 0.0]);
}

#[test]
fn rate_scales_clip_time_and_zero_rate_is_still() {
    let model = Mdl::two_bones().with_clip("loop").model();
    let fast = puppet(model.clone(), &[(2.0, 1.0, false)]);
    assert_close(skinned(&fast, 0.25)[1], [10.0, 10.0]);
    let reverse = puppet(model.clone(), &[(-1.0, 1.0, false)]);
    // -0.5 s wraps to 1.5 s.
    assert_close(skinned(&reverse, 0.5)[1], [10.0, 10.0]);
    let frozen = puppet(model, &[(0.0, 1.0, false)]);
    assert!(!frozen.is_animated());
}

#[test]
fn sole_partial_blend_plays_the_full_clip() {
    let model = Mdl::two_bones().with_clip("loop").model();
    let full = puppet(model.clone(), &[(1.0, 1.0, false)]);
    let full_position = skinned(&full, 1.0)[1];
    assert_close(full_position, [10.0, 20.0]);
    for blend in [0.5, 0.35] {
        let partial = puppet(model.clone(), &[(1.0, blend, false)]);
        assert!(partial.is_animated());
        assert_eq!(skinned(&partial, 1.0)[1], full_position, "blend {blend}");
    }
    let none = puppet(model, &[(1.0, 0.0, false)]);
    assert!(!none.is_animated());
    assert_close(skinned(&none, 1.0)[1], [10.0, 0.0]);
}

#[test]
fn cut_out_limb_reaches_the_clip_pose_under_partial_blend() {
    let mut mdl = Mdl::two_bones();
    mdl.bones[1].1 = translation(100.0, 0.0);
    mdl.vertices[1].0[0] = 100.0;
    mdl.animations.push(Clip {
        id: 7,
        mode: "loop",
        fps: 1.0,
        length: 2,
        tracks: vec![vec![key(0.0, 0.0, 0.0); 3], vec![key(40.0, 0.0, 0.0); 3]],
    });
    let partial = puppet(mdl.model(), &[(1.0, 0.35, false)]);
    // The bind-space vertex at x=100 follows the child by -60.
    assert_eq!(skinned(&partial, 1.0)[1], [40.0, 0.0]);
}

#[test]
fn replacing_layer_weights_are_normalized_by_their_sum() {
    let model = Mdl::two_bones().with_clip("loop").model();
    // The two rates sample the child at y=10 and y=20 at 1 s.
    for (blends, weights, rest_weight, y) in [
        ([0.5, 0.5], [0.5, 0.5], 0.0, 15.0),
        ([0.25, 0.75], [0.25, 0.75], 0.0, 17.5),
        ([0.125, 0.375], [0.25, 0.75], 0.0, 17.5),
        ([1.0, 1.0], [0.5, 0.5], 0.0, 15.0),
        ([2.0, 1.0], [0.5, 0.5], 0.0, 15.0),
        ([0.0, 0.0], [0.0, 0.0], 1.0, 0.0),
        ([f32::NAN, f32::INFINITY], [0.0, 0.0], 1.0, 0.0),
    ] {
        let [first, second] = blends;
        let layered = puppet(model.clone(), &[(0.5, first, false), (1.0, second, false)]);
        assert_eq!(
            layered.weights.as_slice(),
            weights.as_slice(),
            "blends {blends:?}"
        );
        assert_eq!(layered.rest_weight, rest_weight, "blends {blends:?}");
        assert_eq!(
            layered.is_animated(),
            rest_weight == 0.0,
            "blends {blends:?}"
        );
        assert_close(skinned(&layered, 1.0)[1], [10.0, y]);
    }
}

#[test]
fn additive_layer_adds_its_change_from_the_first_key() {
    let mut mdl = Mdl::two_bones().with_clip("loop");
    // A second, additive clip shifting the child by +4 x at 1 s.
    mdl.animations.push(Clip {
        id: 9,
        mode: "loop",
        fps: 1.0,
        length: 2,
        tracks: vec![
            vec![key(0.0, 0.0, 0.0); 3],
            vec![
                key(100.0, 0.0, 0.0),
                key(104.0, 0.0, 0.0),
                key(100.0, 0.0, 0.0),
            ],
        ],
    });
    let model = mdl.model();
    let layers = vec![
        PuppetLayer {
            animation: 0,
            rate: 1.0,
            blend: 1.0,
            additive: false,
        },
        PuppetLayer {
            animation: 1,
            rate: 1.0,
            blend: 0.5,
            additive: true,
        },
    ];
    let both = ImagePuppet::new(model, layers);
    assert_close(skinned(&both, 1.0)[1], [12.0, 20.0]);
}

#[test]
fn rotation_turns_children_about_the_bone_pivot() {
    let mut mdl = Mdl::two_bones();
    // Root rotates 90° about Z at 1 s; the child (and its vertex) swings to (0,10).
    mdl.animations.push(Clip {
        id: 7,
        mode: "single",
        fps: 1.0,
        length: 1,
        tracks: vec![vec![
            key(0.0, 0.0, 0.0),
            key(0.0, 0.0, std::f32::consts::FRAC_PI_2),
        ]],
    });
    let turned = puppet(mdl.model(), &[(1.0, 1.0, false)]);
    assert_close(skinned(&turned, 1.0)[1], [0.0, 10.0]);
    assert_close(skinned(&turned, 1.0)[0], [0.0, 0.0]);
    // Half way: 45°.
    let h = 10.0 * std::f32::consts::FRAC_1_SQRT_2;
    assert_close(skinned(&turned, 0.5)[1], [h, h]);
}

#[test]
fn rotated_bind_pose_with_matching_keys_is_the_rest_mesh() {
    // A rest bone rotated 90°; clip keys repeat that rotation, so nothing moves.
    let mut mdl = Mdl::two_bones();
    let mut rotated = translation(10.0, 0.0);
    rotated[0] = 0.0;
    rotated[1] = 1.0;
    rotated[4] = -1.0;
    rotated[5] = 0.0;
    mdl.bones[1].1 = rotated;
    mdl.animations.push(Clip {
        id: 7,
        mode: "loop",
        fps: 1.0,
        length: 1,
        tracks: vec![
            vec![key(0.0, 0.0, 0.0); 2],
            vec![key(10.0, 0.0, std::f32::consts::FRAC_PI_2); 2],
        ],
    });
    let held = puppet(mdl.model(), &[(1.0, 1.0, false)]);
    let out = skinned(&held, 0.3);
    assert_close(out[1], [10.0, 0.0]);
    assert_close(out[2], [5.0, 2.0]);
}

/// Per-frame CPU cost of posing and skinning local puppets (files stay outside git):
/// `WLR_PUPPET_BENCH=a.mdl:<animation id or *>,… cargo test --release -p wlr-content --lib
/// puppet_skin_cost -- --ignored --nocapture`.
#[test]
#[ignore = "measurement on local Workshop files"]
fn puppet_skin_cost() {
    let spec = std::env::var("WLR_PUPPET_BENCH").expect("WLR_PUPPET_BENCH");
    for entry in spec.split(',') {
        let (path, id) = entry.rsplit_once(':').expect("path:animation");
        let bytes = std::fs::read(path).expect("readable puppet");
        let PuppetParse::Model(model) = parse_puppet(path, &bytes).expect("puppet parses") else {
            panic!("{path}: no skeleton");
        };
        let model = Arc::new(model);
        // `*` takes the first clip.
        let animation = if id == "*" {
            0
        } else {
            model
                .animation_index(id.parse().expect("integer id"))
                .expect("animation")
        };
        let (vertices, bones) = (model.vertices().len(), model.bone_count());
        for clip in model.animations() {
            println!(
                "{path}: clip {} {:?} {:.3} s",
                clip.id(),
                clip.mode(),
                clip.duration()
            );
        }
        let puppet = ImagePuppet::new(
            model,
            vec![PuppetLayer {
                animation,
                rate: 1.0,
                blend: 1.0,
                additive: false,
            }],
        );
        let mut scratch = PoseScratch::default();
        let mut out = Vec::new();
        let frames = 20_000u32;
        let start = std::time::Instant::now();
        for frame in 0..frames {
            puppet.skin(f64::from(frame) / 60.0, &mut scratch, &mut out);
            std::hint::black_box(&out);
        }
        let per = start.elapsed() / frames;
        println!("{path}: {vertices} vertices, {bones} bones: {per:?} per frame");
    }
}

/// Counts heap allocations of the current thread only, so parallel tests in
/// this binary do not disturb a measurement.
#[allow(unsafe_code)]
mod counting {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
    };

    thread_local! {
        static COUNT: Cell<u64> = const { Cell::new(0) };
    }

    fn count() {
        // `try_with`: allocations during thread teardown are simply not counted.
        let _ = COUNT.try_with(|cell| cell.set(cell.get() + 1));
    }

    pub struct Counting;

    // SAFETY: every method forwards its exact arguments to `System`, which
    // upholds the GlobalAlloc contract; the const thread-local counter has no
    // destructor and never allocates.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count();
            // SAFETY: the caller's layout contract is forwarded unchanged.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            count();
            // SAFETY: the caller's layout contract is forwarded unchanged.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: ptr/layout came from this allocator, i.e. from `System`.
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            count();
            // SAFETY: ptr/layout came from `System`; new_size is the caller's.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    #[global_allocator]
    static GLOBAL: Counting = Counting;

    /// Allocations and reallocations of this thread so far.
    pub fn now() -> u64 {
        COUNT.with(Cell::get)
    }
}

/// A replacing clip under a partial blend plus an additive clip that both
/// moves and turns the child, so every additive branch (translation, scale,
/// rotation slerp) runs.
fn additive_puppet() -> ImagePuppet {
    let mut mdl = Mdl::two_bones().with_clip("loop");
    mdl.animations.push(Clip {
        id: 9,
        mode: "loop",
        fps: 1.0,
        length: 2,
        tracks: vec![
            vec![key(0.0, 0.0, 0.0), key(1.0, 0.0, 0.3), key(0.0, 0.0, 0.0)],
            vec![
                key(100.0, 0.0, 0.0),
                key(104.0, 3.0, 1.1),
                key(100.0, 0.0, 0.0),
            ],
        ],
    });
    let layers = vec![
        PuppetLayer {
            animation: 0,
            rate: 1.0,
            blend: 0.7,
            additive: false,
        },
        PuppetLayer {
            animation: 1,
            rate: 0.8,
            blend: 0.6,
            additive: true,
        },
    ];
    ImagePuppet::new(mdl.model(), layers)
}

/// Bit patterns of the additive blend, pinned before the scratch-buffer change.
#[test]
fn additive_pose_matches_pinned_bits() {
    let puppet = additive_puppet();
    let mut scratch = PoseScratch::default();
    let mut out = Vec::new();
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for step in 0..24u32 {
        puppet.skin(f64::from(step) * 0.173, &mut scratch, &mut out);
        for value in out.iter().flatten() {
            for byte in value.to_bits().to_le_bytes() {
                hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
    // Re-pinned: replacing weights are normalized (decision `scene/puppet-layer-weights-normalized`).
    assert_eq!(hash, 0x4d85_5752_8d5b_1232, "hash {hash:#018x}");
}

/// Once the scratch and output buffers are warm, posing with an additive
/// layer allocates nothing.
#[test]
fn steady_state_additive_pose_does_not_allocate() {
    let puppet = additive_puppet();
    let mut scratch = PoseScratch::default();
    let mut out = Vec::new();
    puppet.skin(0.5, &mut scratch, &mut out);
    let before = counting::now();
    puppet.skin(1.25, &mut scratch, &mut out);
    let allocations = counting::now() - before;
    assert_eq!(allocations, 0, "steady-state pose allocated");
}
