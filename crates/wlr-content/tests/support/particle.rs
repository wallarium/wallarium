use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

pub struct Fixture(pub PathBuf);

impl Fixture {
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-particle-compound-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for directory in ["particles", "materials", "models", "shaders"] {
            std::fs::create_dir_all(path.join(directory)).unwrap();
        }
        let fixture = Self(path);
        fixture.write(
            "project.json",
            br#"{"type":"scene","file":"scene.json","title":"Compound sprites"}"#,
        );
        fixture.scene(json!([{"particle":"particles/root.json", "origin":"100 100 0"}]));
        fixture.node("root", &node());
        fixture.write("materials/original.json", br#"{"passes":[{"shader":"genericparticle","blending":"additive","textures":["original"]}]}"#);
        fixture.write("models/base.json", br#"{"material":"materials/base.json"}"#);
        fixture.write(
            "materials/base.json",
            br#"{"passes":[{"shader":"genericimage2","textures":["original"]}]}"#,
        );
        for (name, bytes) in [
            (
                "genericparticle.vert",
                include_bytes!("../../src/shader/reference/genericparticle.vert").as_slice(),
            ),
            (
                "genericparticle.frag",
                include_bytes!("../../src/shader/reference/genericparticle.frag").as_slice(),
            ),
            (
                "genericimage2.vert",
                include_bytes!("../../src/shader/reference/genericimage2.vert").as_slice(),
            ),
            (
                "genericimage2.frag",
                include_bytes!("../../src/shader/reference/genericimage2.frag").as_slice(),
            ),
        ] {
            fixture.write(&format!("shaders/{name}"), bytes);
        }
        fixture.write("materials/original.tex", &texture([255; 4]));
        fixture
    }

    pub fn write(&self, path: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(path), bytes).unwrap();
    }

    pub fn node(&self, name: &str, value: &Value) {
        self.write(
            &format!("particles/{name}.json"),
            &serde_json::to_vec(value).unwrap(),
        );
    }

    pub fn scene(&self, objects: Value) {
        self.write("scene.json", &serde_json::to_vec(&json!({"general":{"orthogonalprojection":{"width":200,"height":200}},"objects":objects})).unwrap());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn node() -> Value {
    json!({"flags":0,"maxcount":16,"material":"materials/original.json","emitter":[{"name":"sphererandom","rate":1}],"initializer":[{"name":"lifetimerandom","min":10,"max":10}],"operator":[],"starttime":1})
}

pub fn texture(rgba: [u8; 4]) -> Vec<u8> {
    let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [0u32, 2, 1, 1, 1, 1, 0] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.extend_from_slice(b"TEXB0001\0");
    for value in [1u32, 1, 1, 1, 4] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.extend_from_slice(&rgba);
    out
}
