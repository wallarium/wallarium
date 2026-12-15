//! Synthetic heavy scene: large translucent image layers, several dense particle
//! systems, global bloom and camera shake. Generated at runtime from first-party
//! fixtures only (no Steam assets). Per-layer effects are absent on purpose:
//! native effects need external shader sources and authored effects need the
//! trusted shader worker.
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;

const LAYERS: usize = 6;
const LAYER_SIZE: u32 = 1024;
const PARTICLE_SYSTEMS: usize = 4;
const SHADERS: [(&str, &[u8]); 4] = [
    (
        "genericimage2.vert",
        include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.vert"),
    ),
    (
        "genericimage2.frag",
        include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.frag"),
    ),
    (
        "genericparticle.vert",
        include_bytes!("../../../wlr-content/src/shader/reference/genericparticle.vert"),
    ),
    (
        "genericparticle.frag",
        include_bytes!("../../../wlr-content/src/shader/reference/genericparticle.frag"),
    ),
];

/// Uncompressed RGBA8 TEX with one image and one mip.
fn tex(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
    let mut out = b"TEXV0005\0TEXI0001\0".to_vec();
    for value in [0u32, 2, width, height, width, height, 0] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.extend_from_slice(b"TEXB0001\0");
    for value in [1u32, 1, width, height, width * height * 4] {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.reserve((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            out.extend_from_slice(&pixel(x, y));
        }
    }
    out
}

fn write(root: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    std::fs::write(root.join(name), bytes).with_context(|| format!("writing {name}"))
}

fn json_file(root: &Path, name: &str, value: &Value) -> Result<()> {
    write(root, name, &serde_json::to_vec_pretty(value)?)
}

/// Writes (or overwrites) the synthetic heavy scene project under `root`.
pub(crate) fn write_heavy(root: &Path) -> Result<()> {
    for directory in ["materials", "models", "particles", "shaders"] {
        std::fs::create_dir_all(root.join(directory))?;
    }
    for (name, bytes) in SHADERS {
        write(root, &format!("shaders/{name}"), bytes)?;
    }
    json_file(
        root,
        "project.json",
        &json!({"type":"scene","file":"scene.json","title":"bench heavy (synthetic)"}),
    )?;
    let mut objects = Vec::new();
    for layer in 0..LAYERS {
        let name = format!("layer{layer}");
        let phase = layer as u32 * 37;
        let texture = tex(LAYER_SIZE, LAYER_SIZE, |x, y| {
            let wave = ((x + phase) ^ (y * 3 + phase)) & 0xff;
            [
                (x / 4 + phase) as u8,
                (y / 4) as u8,
                wave as u8,
                if layer == 0 {
                    255
                } else {
                    96 + (wave / 2) as u8
                },
            ]
        });
        write(root, &format!("materials/{name}.tex"), &texture)?;
        json_file(
            root,
            &format!("materials/{name}.json"),
            &json!({"passes":[{"shader":"genericimage2","blending":"translucent","textures":[name]}]}),
        )?;
        json_file(
            root,
            &format!("models/{name}.json"),
            &json!({"material": format!("materials/{name}.json")}),
        )?;
        objects.push(json!({
            "id": layer + 1,
            "image": format!("models/{name}.json"),
            "origin": "960 540 0",
            "size": "1920 1080",
            "alpha": if layer == 0 { 1.0 } else { 0.5 },
        }));
    }
    let sprite = tex(64, 64, |x, y| {
        let dx = x as f32 - 31.5;
        let dy = y as f32 - 31.5;
        let falloff = (1.0 - (dx * dx + dy * dy).sqrt() / 32.0).clamp(0.0, 1.0);
        [255, 230, 200, (falloff * 255.0) as u8]
    });
    write(root, "materials/spark.tex", &sprite)?;
    json_file(
        root,
        "materials/spark.json",
        &json!({"passes":[{"shader":"genericparticle","blending":"additive","textures":["spark"]}]}),
    )?;
    for system in 0..PARTICLE_SYSTEMS {
        let name = format!("particles/system{system}.json");
        json_file(
            root,
            &name,
            &json!({
                "flags": 0,
                "maxcount": 4000,
                "material": "materials/spark.json",
                "starttime": 4,
                "emitter": [{"name":"sphererandom","rate":700,"distancemax":700}],
                "initializer": [
                    {"name":"lifetimerandom","min":3,"max":6},
                    {"name":"sizerandom","min":6,"max":22},
                    {"name":"alpharandom","min":0.3,"max":0.9},
                    {"name":"velocityrandom","min":"-80 -80 0","max":"80 80 0"}
                ],
                "operator": [
                    {"name":"movement","gravity":"0 -15 0"},
                    {"name":"alphafade","fadeintime":0.1,"fadeouttime":0.6}
                ],
                "renderer": [{"name":"sprite"}]
            }),
        )?;
        objects.push(json!({
            "id": 100 + system,
            "particle": name,
            "origin": format!("{} {} 0", 480 + 320 * system, 300 + 160 * (system % 3)),
        }));
    }
    json_file(
        root,
        "scene.json",
        &json!({
            "general": {
                "orthogonalprojection": {"width":1920,"height":1080},
                "bloom": true,
                "bloomstrength": 1.5,
                "bloomthreshold": 0.55,
                "camerashake": true,
                "camerashakeamplitude": 0.4,
                "camerashakeroughness": 0.2,
                "camerashakespeed": 1.0
            },
            "objects": objects
        }),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn heavy_scene_loads_with_bloom_shake_layers_and_particles() {
        let root = std::env::temp_dir().join(format!("wlr-bench-heavy-{}", std::process::id()));
        super::write_heavy(&root).expect("write scene");
        let scene = wlr_content::load_scene(&root, None).expect("scene loads");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(scene.images.len(), super::LAYERS);
        assert_eq!(scene.particles.len(), super::PARTICLE_SYSTEMS);
        assert!(scene.bloom.is_some());
    }
}
