//! What the forces make of particles whose emitter is left at its defaults, from
//! the scene file to their places on the screen: sparks along a blade of
//! 946001349, which the pointer drives apart and the turbulence draws into tongues.
use super::*;

const SCENE: [u32; 2] = [1000, 2000];
/// The blade stands upright at this column, all along the scene.
const BLADE: f32 = 500.;
/// Half of the authored threshold.
const RADIUS: f32 = 64.;

struct Fixture(std::path::PathBuf);
impl Fixture {
    fn new(name: &str, operators: &str) -> Self {
        let root = format!("wlr-authored-field-{}-{name}", std::process::id());
        let fixture = Self(std::env::temp_dir().join(root));
        for directory in ["particles", "materials", "shaders"] {
            std::fs::create_dir_all(fixture.0.join(directory)).unwrap();
        }
        fixture.write("project.json", br#"{"type":"scene","file":"scene.json"}"#);
        fixture.write("materials/root.json", br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["root"]}]}"#);
        fixture.write(
            "shaders/genericparticle.vert",
            include_bytes!("../../../wlr-content/src/shader/reference/genericparticle.vert"),
        );
        fixture.write(
            "shaders/genericparticle.frag",
            include_bytes!("../../../wlr-content/src/shader/reference/genericparticle.frag"),
        );
        let mut texture = b"TEXV0005\0TEXI0001\0".to_vec();
        for value in [0u32, 2, 2, 1, 2, 1, 0] {
            texture.extend_from_slice(&value.to_le_bytes());
        }
        texture.extend_from_slice(b"TEXB0001\0");
        for value in [1u32, 1, 2, 1, 8] {
            texture.extend_from_slice(&value.to_le_bytes());
        }
        texture.extend_from_slice(&[255; 8]);
        fixture.write("materials/root.tex", &texture);
        // Worldspace; neither `directions` nor `distancemax`.
        let system = format!(
            r#"{{"maxcount":6000,"flags":1,"material":"materials/root.json","starttime":3,
            "controlpoint":[{{"id":0}},{{"id":1,"flags":1}}],
            "emitter":[{{"name":"sphererandom","rate":3000}}],
            "initializer":[{{"name":"lifetimerandom","min":2,"max":2}},{{"name":"sizerandom","min":5,"max":5}}],
            "operator":[{{"name":"movement","drag":4,"gravity":"0 0 0"}},{operators}]}}"#
        );
        fixture.write("particles/blade.json", system.as_bytes());
        // Flat across, three times as long up.
        let scene = format!(
            r#"{{"general":{{"orthogonalprojection":{{"width":{},"height":{}}},"clearcolor":"0 0 0"}},
            "objects":[{{"particle":"particles/blade.json","origin":"{BLADE} 1000 0","scale":"0 3 1"}}]}}"#,
            SCENE[0], SCENE[1]
        );
        fixture.write("scene.json", scene.as_bytes());
        fixture
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }
    /// Places on the scene from its middle, after three seconds of frames.
    fn sparks(&self, pointer: Option<[f32; 2]>) -> Vec<[f32; 2]> {
        let scene = wlr_content::load_scene(&self.0, None).unwrap();
        let mut simulation = Simulation::new(&scene.particles[0], SEED).unwrap();
        simulation
            .set_model(scene.particles[0].placement.model)
            .unwrap();
        let pointer = pointer.map(|[x, y]| [0.5 + x / SCENE[0] as f32, 0.5 + y / SCENE[1] as f32]);
        simulation.set_pointer_position(pointer, SCENE);
        let mut sparks = Vec::new();
        for frame in 0..=180_u32 {
            let time = Duration::from_secs(1) * frame / 60;
            sparks = simulation
                .snapshot(time)
                .unwrap()
                .iter()
                .map(|spark| [spark.position_size[0], spark.position_size[1]])
                .collect();
        }
        sparks
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// How many sparks lie in the ring around `center`.
fn ring(sparks: &[[f32; 2]], center: [f32; 2], from: f32, to: f32) -> usize {
    let inside = |spark: &&[f32; 2]| {
        let distance = (spark[0] - center[0]).hypot(spark[1] - center[1]);
        (from..to).contains(&distance)
    };
    sparks.iter().filter(inside).count()
}

const PUSH: &str = r#"{"name":"controlpointattract","controlpoint":1,"origin":"0 0 0","scale":-10000,"threshold":128}"#;

#[test]
fn a_pointer_at_the_blade_clears_a_circle_and_heaps_the_sparks_around_it() {
    let fixture = Fixture::new("push", PUSH);
    // Beside the blade, so everybody is pushed one way.
    let pointer = [-20., 0.];
    let still = fixture.sparks(None);
    let pushed = fixture.sparks(Some(pointer));
    let (before, after) = (
        ring(&still, pointer, 0., RADIUS),
        ring(&pushed, pointer, 0., RADIUS),
    );
    assert!(before > 200, "{before} sparks of the blade in the circle");
    assert!(
        after * 8 < before,
        "{after} of {before} stayed in the circle"
    );
    // They stop where drag leaves them, outside of the circle.
    let (rest, heap) = (
        ring(&still, pointer, RADIUS, 6. * RADIUS),
        ring(&pushed, pointer, RADIUS, 6. * RADIUS),
    );
    assert!(
        heap > rest + before / 2,
        "{heap} around it, {rest} without the pointer"
    );
}

#[test]
fn neighbours_drift_together_in_the_turbulence() {
    let fixture = Fixture::new(
        "tongues",
        r#"{"name":"turbulence","scale":0.0053,"speedmin":200,"speedmax":200,"timescale":0}"#,
    );
    let sparks = fixture.sparks(None);
    // How far from the blade, in stretches of 16 units along it.
    let mut stretches = std::collections::BTreeMap::<i32, Vec<f32>>::new();
    for [across, along] in sparks {
        stretches
            .entry((along / 16.).floor() as i32)
            .or_default()
            .push(across);
    }
    // Newborn sparks are on the blade wherever they are born, so compare the
    // furthest of each stretch with the way most of its sparks went.
    let together = stretches
        .values()
        .filter(|stretch| stretch.len() >= 20)
        .map(|stretch| {
            let sum: f32 = stretch.iter().sum();
            let all: f32 = stretch.iter().map(|across| across.abs()).sum();
            sum.abs() / all
        })
        .collect::<Vec<_>>();
    let mean = together.iter().sum::<f32>() / together.len() as f32;
    assert!(together.len() > 60, "{}", together.len());
    assert!(mean > 0.7, "one way for {mean} of the drift");
}
