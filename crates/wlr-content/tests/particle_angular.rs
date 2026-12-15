//! First-party angular particle fixtures exercise the public CPU scene loader.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};
use wlr_content::{ContentError, ParticleAngularMotion, load_scene};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-particle-angular-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for directory in ["particles", "materials", "shaders"] {
            std::fs::create_dir_all(path.join(directory)).unwrap();
        }
        let fixture = Self(path);
        fixture.write(
            "project.json",
            br#"{"type":"scene","file":"scene.json","title":"Angular fixture"}"#,
        );
        fixture.write("scene.json", br#"{"general":{"orthogonalprojection":{"width":200,"height":200}},"objects":[{"particle":"particles/original.json","instanceoverride":{"speed":0.5}}]}"#);
        fixture.write("materials/original.json", br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["original"]}]}"#);
        fixture.write(
            "shaders/genericparticle.vert",
            include_bytes!("../src/shader/reference/genericparticle.vert"),
        );
        fixture.write(
            "shaders/genericparticle.frag",
            include_bytes!("../src/shader/reference/genericparticle.frag"),
        );
        let mut texture = b"TEXV0005\0TEXI0001\0".to_vec();
        for value in [0u32, 2, 1, 1, 1, 1, 0] {
            texture.extend_from_slice(&value.to_le_bytes());
        }
        texture.extend_from_slice(b"TEXB0001\0");
        for value in [1u32, 1, 1, 1, 4] {
            texture.extend_from_slice(&value.to_le_bytes());
        }
        texture.extend_from_slice(&[255; 4]);
        fixture.write("materials/original.tex", &texture);
        fixture
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }

    fn load(&self, data: &Value) -> Result<wlr_content::Scene, ContentError> {
        self.write(
            "particles/original.json",
            &serde_json::to_vec(data).unwrap(),
        );
        load_scene(&self.0, None)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn particle() -> Value {
    json!({
        "flags": 0, "maxcount": 16, "material": "materials/original.json",
        "emitter": [{"name":"sphererandom", "rate":1}],
        "initializer": [{"name":"angularvelocityrandom", "min":"1 -2 3", "max":"-4 5 -6"}],
        "operator": [{"name":"angularmovement", "force":"0.25 -0.5 1"}]
    })
}

#[test]
fn angular_fields_retain_authored_units_endpoints_and_unapplied_speed() {
    let fixture = Fixture::new();
    let scene = fixture.load(&particle()).unwrap();
    let system = &scene.particles[0];
    assert_eq!(system.speed, 0.5);
    assert_eq!(
        system.angular_motion,
        Some(ParticleAngularMotion {
            velocity_min: [1., -2., 3.],
            velocity_max: [-4., 5., -6.],
            acceleration: [0.25, -0.5, 1.],
            drag: 0.,
        }),
        "the parser preserves radians and defers the one speed factor to simulation"
    );
}

#[test]
fn angular_defaults_and_absent_operator_have_distinct_semantics() {
    let fixture = Fixture::new();
    let mut data = particle();
    data["initializer"] = json!([]);
    data["operator"] = json!([{"name":"angularmovement"}]);
    let scene = fixture.load(&data).unwrap();
    assert_eq!(
        scene.particles[0].angular_motion,
        Some(ParticleAngularMotion {
            velocity_min: [0.; 3],
            velocity_max: [0.; 3],
            acceleration: [0.; 3],
            drag: 0.,
        })
    );
    data["initializer"] = json!([{"name":"angularvelocityrandom"}]);
    let scene = fixture.load(&data).unwrap();
    let motion = scene.particles[0].angular_motion.unwrap();
    assert_eq!(motion.velocity_min, [0., 0., -5.]);
    assert_eq!(motion.velocity_max, [0., 0., 5.]);
    data["operator"] = json!([]);
    assert_eq!(
        fixture.load(&data).unwrap().particles[0].angular_motion,
        None,
        "an initializer alone must not fabricate movement"
    );
}

#[test]
fn unsupported_angular_semantics_are_explicit_capability_errors() {
    let fixture = Fixture::new();
    for (component, value) in [
        (
            "operator",
            json!([{"name":"angularmovement", "blendinstart":0.2}]),
        ),
        (
            "operator",
            json!([{"name":"angularmovement", "unknownforce":1}]),
        ),
        (
            "operator",
            json!([{"name":"angularmovement"}, {"name":"angularmovement"}]),
        ),
        (
            "initializer",
            json!([{"name":"angularvelocityrandom", "exponent":2}]),
        ),
        (
            "initializer",
            json!([{"name":"angularvelocityrandom", "unknownbias":1}]),
        ),
        (
            "initializer",
            json!([{"name":"angularvelocityrandom"}, {"name":"angularvelocityrandom"}]),
        ),
        (
            "children",
            json!([{"name":"particles/child.json", "type":"eventcustom"}]),
        ),
    ] {
        let mut data = particle();
        data[component] = value;
        assert!(
            matches!(fixture.load(&data), Err(ContentError::Unsupported { .. })),
            "unsupported {component}: {data}"
        );
    }
    assert!(
        fixture.load(&particle()).is_ok(),
        "a rejected fixture must not poison the next load"
    );
}

#[test]
fn angular_numeric_limits_and_malformed_vectors_fail_before_rendering() {
    let fixture = Fixture::new();
    for (component, field, bad) in [
        ("initializer", "min", json!("NaN 0 0")),
        ("initializer", "max", json!("0 inf 0")),
        ("initializer", "max", json!([0, 0, 1_000_001])),
        ("initializer", "min", json!([0, 0])),
        ("operator", "force", json!("0 0 -1000001")),
        ("operator", "force", json!(true)),
    ] {
        let mut data = particle();
        data[component][0][field] = bad;
        assert!(
            matches!(fixture.load(&data), Err(ContentError::Invalid { .. })),
            "invalid {component}.{field}: {data}"
        );
    }
}
