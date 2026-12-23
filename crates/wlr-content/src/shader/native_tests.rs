use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{NativeMatch, NativeShader};
use crate::{
    Limits, SceneLoadOptions,
    assets::Assets,
    shader::{
        model::{CompileRequest, CompileResponse},
        worker::{NoCompileHost, ShaderCompileHost, ShaderHostError, serve},
    },
};

struct InProcess;

impl ShaderCompileHost for InProcess {
    fn transact(
        &self,
        request: &CompileRequest,
        _: Instant,
        _: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        let bytes = serde_json::to_vec(request).expect("fixture request encodes");
        Ok(serve(
            serde_json::from_slice(&bytes).expect("fixture request decodes"),
        ))
    }
}

fn check(
    assets: &Path,
    shader: NativeShader,
    combos: &[(&str, i64)],
    slots: &[u32],
    host: Option<&(dyn ShaderCompileHost + Sync)>,
) -> NativeMatch {
    let assets = Assets::open(assets, None, Limits::default()).unwrap();
    let values: Vec<(String, Value)> = combos
        .iter()
        .map(|&(name, value)| (name.to_owned(), json!(value)))
        .collect();
    let combos = values
        .iter()
        .map(|(name, value)| (name.clone(), value))
        .collect();
    let textures: BTreeMap<u32, String> = slots
        .iter()
        .map(|&slot| (slot, format!("slot{slot}")))
        .collect();
    let options = host.map(|shader_host| SceneLoadOptions {
        shader_host,
        deadline: Instant::now() + Duration::from_secs(60),
        cancel: &|| false,
    });
    shader
        .check(&assets, shader.name(), &combos, &textures, options.as_ref())
        .unwrap()
}

fn fixture(shader: NativeShader, edit: impl Fn(&str) -> String) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("shaders")).unwrap();
    for (stage, source) in ["vert", "frag"].into_iter().zip(shader.reference()) {
        let path = format!("shaders/{}.{stage}", shader.name());
        std::fs::write(root.path().join(path), edit(source)).unwrap();
    }
    root
}

/// Combos the materials of the native image path set.
const IMAGE_VARIANTS: [&[(&str, i64)]; 4] = [
    &[],
    &[("VERSION", 2)],
    &[("SPRITESHEET", 1)],
    &[("SPRITESHEET", 1), ("VERSION", 2)],
];

type Combos = Vec<(&'static str, i64)>;

/// Every variant the native particle path draws.
fn particle_variants() -> Vec<(Combos, Vec<u32>)> {
    let sheet = [("SPRITESHEET", 1), ("THICKFORMAT", 1)];
    let mut variants = Vec::new();
    for frames in [
        Vec::new(),
        sheet.to_vec(),
        [&sheet[..], &[("SPRITESHEETBLEND", 1)]].concat(),
    ] {
        for trail in [&[][..], &[("TRAILRENDERER", 1), ("THICKFORMAT", 1)]] {
            for (refraction, slots) in [
                (&[][..], &[0][..]),
                (&[("REFRACT", 1)], &[0]),
                (&[("REFRACT", 1), ("NORMALMAP", 1)], &[0, 1]),
                (
                    &[("REFRACT", 1), ("NORMALMAP", 1), ("TEX1FORMAT", 4)],
                    &[0, 1],
                ),
                (
                    &[("REFRACT", 1), ("NORMALMAP", 1), ("TEX1FORMAT", 8)],
                    &[0, 1],
                ),
            ] {
                // The sprite conversion is independent of refraction.
                let formats = if refraction.is_empty() {
                    &[0, 7, 8, 9][..]
                } else {
                    &[0]
                };
                for &format in formats {
                    let combos =
                        [&frames[..], trail, refraction, &[("TEX0FORMAT", format)]].concat();
                    variants.push((combos, slots.to_vec()));
                }
            }
        }
    }
    variants
}

#[test]
fn reference_itself_needs_no_compiler() {
    for shader in [
        NativeShader::Image,
        NativeShader::Particle,
        NativeShader::Solid,
    ] {
        let root = fixture(shader, str::to_owned);
        for host in [
            None,
            Some(&NoCompileHost as &(dyn ShaderCompileHost + Sync)),
        ] {
            assert_eq!(
                check(root.path(), shader, &[], &[0], host),
                NativeMatch::Same
            );
        }
    }
}

#[test]
fn reformatted_shader_keeps_the_native_path_in_every_variant() {
    let edit = |source: &str| format!("// engine build 2\n{}", source.replace("    ", "\t"));
    let root = fixture(NativeShader::Particle, edit);
    for (combos, slots) in particle_variants() {
        assert_eq!(
            check(
                root.path(),
                NativeShader::Particle,
                &combos,
                &slots,
                Some(&InProcess)
            ),
            NativeMatch::Same,
            "{combos:?}"
        );
    }
    let root = fixture(NativeShader::Image, edit);
    for combos in IMAGE_VARIANTS {
        assert_eq!(
            check(
                root.path(),
                NativeShader::Image,
                combos,
                &[0],
                Some(&InProcess)
            ),
            NativeMatch::Same,
            "{combos:?}"
        );
    }
    assert_eq!(
        check(root.path(), NativeShader::Image, &[], &[0], None),
        NativeMatch::Unverified,
        "a changed source is not trusted without the compiler"
    );
}

#[test]
fn changed_picture_leaves_the_native_path_only_in_the_affected_variant() {
    let root = fixture(NativeShader::Particle, |source| {
        let changed = source.replace("background).rgb", "background).rgb * 0.5");
        format!("{changed}\n")
    });
    let check = |combos: &[(&str, i64)]| {
        check(
            root.path(),
            NativeShader::Particle,
            combos,
            &[0],
            Some(&InProcess),
        )
    };
    assert_eq!(check(&[]), NativeMatch::Same);
    let NativeMatch::Different(difference) = check(&[("REFRACT", 1)]) else {
        panic!("a dimmed background is another picture");
    };
    assert!(difference.contains("color.x"), "{difference}");
}

/// Checks the native paths against a Wallpaper Engine installation named by
/// `WLR_ASSETS_ROOT`. Without it there is nothing to compare: the state of a
/// Steam library is not a property of this source tree.
#[test]
fn engine_shaders_under_the_named_assets_root_match_the_references() {
    let Some(root) = std::env::var_os("WLR_ASSETS_ROOT").map(PathBuf::from) else {
        eprintln!("skipping engine shader comparison: WLR_ASSETS_ROOT is unset");
        return;
    };
    let mut differences = Vec::new();
    let mut compare = |shader, combos: &[(&str, i64)], slots: &[u32]| {
        let answer = check(&root, shader, combos, slots, Some(&InProcess));
        if answer != NativeMatch::Same {
            differences.push(format!("{shader:?} {combos:?}: {answer:?}"));
        }
    };
    for combos in IMAGE_VARIANTS {
        compare(NativeShader::Image, combos, &[0]);
    }
    compare(NativeShader::Solid, &[], &[]);
    for (combos, slots) in particle_variants() {
        compare(NativeShader::Particle, &combos, &slots);
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

#[test]
fn a_comparison_names_the_bound_slots_not_the_textures_in_them() {
    let root = fixture(NativeShader::Image, |source| {
        format!("// rewritten\n{source}")
    });
    let assets = Assets::open(root.path(), None, Limits::default()).unwrap();
    let options = SceneLoadOptions {
        shader_host: &NoCompileHost,
        deadline: Instant::now() + Duration::from_secs(60),
        cancel: &|| false,
    };
    let request = |texture: &str| {
        let textures = BTreeMap::from([(0, texture.to_owned())]);
        let request = NativeShader::Image
            .request(
                &assets,
                "genericimage2",
                &BTreeMap::new(),
                &textures,
                Some(&options),
            )
            .unwrap();
        let super::NativeRequest::Compare(comparison) = request else {
            panic!("a rewritten shader is compared")
        };
        serde_json::to_vec(&CompileRequest::Compare(comparison)).unwrap()
    };
    // Two scenes with their own layer images share one answer.
    assert_eq!(
        request("materials/first-scene"),
        request("materials/second")
    );
}
