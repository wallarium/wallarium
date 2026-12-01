use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use scene_shader_spike::{
    frontend::{pack_uniform_block, prepare},
    input::{Sources, load_effect_at, validate_path},
    model::*,
};
use serde_json::{Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "scn-spike-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(p.join("shaders")).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }
    fn sources(&self, shared: Option<&Path>) -> Sources {
        Sources::open(
            self.path(),
            shared,
            Instant::now() + Duration::from_secs(60),
        )
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn source(vertex: &str, fragment: &str) -> SourceProgram {
    SourceProgram {
        label: "first-party-any-name".into(),
        vertex: vertex.into(),
        fragment: fragment.into(),
        material_constants: BTreeMap::new(),
        override_constants: BTreeMap::new(),
        material_combos: BTreeMap::new(),
        override_combos: BTreeMap::new(),
        material_textures: BTreeMap::new(),
        override_textures: BTreeMap::new(),
        closure: Vec::new(),
    }
}
const VERTEX: &str = "attribute vec3 position; varying vec2 uv; void main(){gl_Position=vec4(position,1.0);uv=position.xy;}";
const FRAGMENT: &str = "varying vec2 uv; void main(){gl_FragColor=vec4(uv,0.3,1.0);}";
fn package(name: &str, payload: &[u8]) -> Vec<u8> {
    let mut b = 8u32.to_le_bytes().to_vec();
    b.extend_from_slice(b"PKGV0024");
    b.extend_from_slice(&1u32.to_le_bytes());
    b.extend_from_slice(&(name.len() as u32).to_le_bytes());
    b.extend_from_slice(name.as_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    b.extend_from_slice(payload);
    b
}

#[test]
fn arbitrary_source_not_diagnostic_label_determines_normalized_program() {
    let mut raw = source(VERTEX, FRAGMENT);
    let first = prepare(&raw).unwrap();
    raw.label = "renamed-unknown-new-name".into();
    assert_eq!(first.source_sha256, prepare(&raw).unwrap().source_sha256);
    raw.fragment = raw.fragment.replace("0.3", "0.8");
    assert_ne!(first.source_sha256, prepare(&raw).unwrap().source_sha256);
}
#[test]
fn exact_metadata_identifier_and_instance_precedence_without_alias_rewrite() {
    let fragment = "uniform float amount; // {\"material\":\"legacy_amount\",\"default\":0.2}\nvarying vec2 uv; void main(){gl_FragColor=vec4(uv,amount,1.0);}";
    let mut raw = source(VERTEX, fragment);
    raw.material_constants
        .insert("legacy_amount".into(), json!(0.4));
    raw.override_constants
        .insert("legacy_amount".into(), json!(0.7));
    let input = prepare(&raw).unwrap();
    let field = &input.uniform_blocks[0].fields[0];
    assert_eq!(field.value, Some(ConstantValue::Float(0.7)));
    assert_eq!(field.material.as_deref(), Some("legacy_amount"));
    raw.override_constants.insert("amount".into(), json!(0.9));
    assert_eq!(prepare(&raw).unwrap_err().feature, "unbound_constant");
}
#[test]
fn conditional_declarations_and_stage_specific_uniform_types_follow_authored_combos() {
    let vertex = "#if PERSPECTIVE==0\nuniform vec2 speeds; // {\"material\":\"speed\",\"default\":\"0.1 0.2\"}\n#else\nuniform vec4 speeds; // {\"material\":\"speed\",\"default\":\"0.1 0.2 0.3 0.4\"}\n#endif\nattribute vec3 position; varying vec2 uv; void main(){gl_Position=vec4(position,1.0);uv=speeds.xy;}";
    let fragment = "uniform vec4 speeds; // {\"material\":\"fragment_speed\",\"default\":\"1 2 3 4\"}\nvarying vec2 uv;void main(){gl_FragColor=vec4(uv,0.0,1.0)+speeds;}";
    let mut raw = source(vertex, fragment);
    raw.override_combos.insert("PERSPECTIVE".into(), 0);
    let zero = prepare(&raw).unwrap();
    assert_eq!(zero.uniform_blocks[0].fields[0].ty, ValueType::Vec2);
    assert_eq!(zero.uniform_blocks[1].fields[0].ty, ValueType::Vec4);
    assert_eq!(zero.uniform_blocks[0].binding, 0);
    assert_eq!(zero.uniform_blocks[1].binding, 1);
    raw.override_combos.insert("PERSPECTIVE".into(), 1);
    let one = prepare(&raw).unwrap();
    assert_eq!(one.uniform_blocks[0].fields[0].ty, ValueType::Vec4);
    assert_ne!(zero.source_sha256, one.source_sha256);
}
#[test]
fn sampler_sparse_slots_preserve_holes_and_discover_texture_combo() {
    let fragment = "uniform sampler2D g_Texture0;\nuniform sampler2D g_Texture2; // {\"material\":\"mask\",\"default\":\"util/white\",\"combo\":\"MASK\"}\nvarying vec2 uv;void main(){gl_FragColor=texSample2D(g_Texture0,uv);\n#if MASK==1\ngl_FragColor*=texSample2D(g_Texture2,uv);\n#endif\n}";
    let mut raw = source(VERTEX, fragment);
    raw.override_textures.insert(2, "masks/original".into());
    let input = prepare(&raw).unwrap();
    assert_eq!(
        input.samplers.iter().map(|s| s.slot).collect::<Vec<_>>(),
        [0, 2]
    );
    assert_eq!(input.samplers[1].texture_binding, 6);
    assert_eq!(input.samplers[1].sampler_binding, 7);
    assert_eq!(input.discovered_combos["MASK"], 1);
    assert!(
        input
            .fragment
            .contains("sampler2D(_we_texture2,_we_sampler2)")
    );
}

#[test]
fn active_sampler_requirements_are_refused_independently_of_combo_discovery() {
    for requirement in ["require", "requireany"] {
        for (metadata_combo, combo) in [
            (false, None),
            (true, None),
            (true, Some(0)),
            (true, Some(1)),
        ] {
            let combo_metadata = if metadata_combo {
                ",\"combo\":\"MASK\""
            } else {
                ""
            };
            let fragment = format!(
                "uniform sampler2D g_Texture0; // {{\"{requirement}\":[\"OtherCapability\"]{combo_metadata}}}\nvarying vec2 uv;void main(){{gl_FragColor=texSample2D(g_Texture0,uv);}}"
            );
            let mut raw = source(VERTEX, &fragment);
            raw.override_textures.insert(0, "util/source".into());
            if let Some(value) = combo {
                raw.override_combos.insert("MASK".into(), value);
            }
            assert_eq!(prepare(&raw).unwrap_err().feature, "sampler_requirement");
        }
    }
}

#[test]
fn inactive_sampler_requirements_do_not_refuse_resolved_active_profile() {
    let fragment = "#if MASK==1\nuniform sampler2D g_Texture1; // {\"combo\":\"MASK\",\"require\":[\"OtherCapability\"],\"requireany\":[\"OtherCapability\"],\"default\":\"util/white\"}\n#endif\nvarying vec2 uv;void main(){gl_FragColor=vec4(uv,0.0,1.0);}";
    let mut raw = source(VERTEX, fragment);
    raw.override_combos.insert("MASK".into(), 0);
    assert!(prepare(&raw).unwrap().samplers.is_empty());
    raw.override_combos.clear();
    // With no supplied texture the discovered sampler combo stays undefined/0.
    assert!(prepare(&raw).unwrap().samplers.is_empty());
}

#[test]
fn effect_loader_defaults_material_state_only_when_absent() {
    let project = Fixture::new();
    for (name, value) in [
        ("project.json", json!({"type":"scene","file":"scene.json"})),
        (
            "scene.json",
            json!({"objects":[{"effects":[{"file":"effect.json","passes":[{}]}]}]}),
        ),
        (
            "effect.json",
            json!({"passes":[{"material":"material.json"}]}),
        ),
    ] {
        project.write(name, &serde_json::to_vec(&value).unwrap());
    }
    project.write("shaders/sample.vert", VERTEX.as_bytes());
    project.write("shaders/sample.frag", FRAGMENT.as_bytes());
    project.write("material.json", br#"{"passes":[{"shader":"sample"}]}"#);
    load_effect_at(&mut project.sources(None), "effect.json", "original", 0, 0).unwrap();
    for key in ["blending", "depthtest", "depthwrite", "cullmode"] {
        for value in [json!(17), json!(true), Value::Null, json!([]), json!({})] {
            let mut pass = json!({"shader":"sample"});
            pass[key] = value;
            project.write(
                "material.json",
                &serde_json::to_vec(&json!({"passes":[pass]})).unwrap(),
            );
            assert_eq!(
                load_effect_at(&mut project.sources(None), "effect.json", "original", 0, 0)
                    .unwrap_err()
                    .feature,
                "material_state_type",
                "present malformed {key}"
            );
        }
    }
}
#[test]
fn constant_index_interface_arrays_are_flattened_but_dynamic_index_is_explicit() {
    let vertex = "attribute vec3 position;varying vec2 kernel[2];void main(){gl_Position=vec4(position,1.0);kernel[0]=position.xy;kernel[1]=-position.xy;}";
    let fragment =
        "varying vec2 kernel[2];void main(){gl_FragColor=vec4(kernel[0]+kernel[1],0.0,1.0);}";
    let mut raw = source(vertex, fragment);
    let input = prepare(&raw).unwrap();
    assert_eq!(input.varyings.len(), 2);
    assert_eq!(input.varyings[1].location, 1);
    assert!(input.varyings.iter().all(|v| v.array_len == 1));
    assert!(!input.fragment.contains("kernel ["));
    raw.fragment = fragment.replace("kernel[0]", "kernel[int(gl_FragCoord.x)]");
    assert_eq!(
        prepare(&raw).unwrap_err().feature,
        "dynamic_interface_array_index"
    );
}
#[test]
fn invalid_type_arity_missing_builtin_and_std140_layout_are_checked() {
    let mut raw = source(
        VERTEX,
        "uniform vec3 color; // {\"material\":\"color\",\"default\":\"1 2 3\"}\nuniform float amount; // {\"material\":\"amount\",\"default\":0.5}\nuniform mat3 basis;\nvarying vec2 uv;void main(){gl_FragColor=vec4(color*amount,1.0);}",
    );
    let input = prepare(&raw).unwrap();
    let block = &input.uniform_blocks[0];
    assert_eq!(
        block.fields.iter().map(|f| f.offset).collect::<Vec<_>>(),
        [0, 12, 16]
    );
    assert_eq!(block.byte_len, 64);
    assert!(!input.fragment.contains("layout(offset="));
    // Compile the generated std140 declarations, then verify reflected offsets
    // against the independently computed plan; Naga rejects member layout args.
    scene_shader_spike::compiler::compile(&input, CompilerRoute::NagaGlsl).unwrap();
    assert_eq!(
        pack_uniform_block(block, &BTreeMap::new())
            .unwrap_err()
            .feature,
        "missing_builtin"
    );
    let values = BTreeMap::from([(
        "basis".into(),
        ConstantValue::Floats(vec![1., 2., 3., 4., 5., 6., 7., 8., 9.]),
    )]);
    let bytes = pack_uniform_block(block, &values).unwrap();
    assert_eq!(f32::from_le_bytes(bytes[16..20].try_into().unwrap()), 1.);
    assert_eq!(f32::from_le_bytes(bytes[32..36].try_into().unwrap()), 4.);
    assert_eq!(&bytes[28..32], &[0; 4]);
    raw.override_constants.insert("color".into(), json!("1 2"));
    assert_eq!(
        prepare(&raw).unwrap_err().feature,
        "constant_arity_or_range"
    );
}
#[test]
fn unknown_require_and_link_mismatch_never_become_empty_success() {
    assert_eq!(
        prepare(&source(VERTEX, "#require LightingV1\nvoid main(){}"))
            .unwrap_err()
            .feature,
        "require_capability"
    );
    assert_eq!(
        prepare(&source(
            VERTEX,
            "varying vec3 uv;void main(){gl_FragColor=vec4(uv,1.0);}"
        ))
        .unwrap_err()
        .feature,
        "linked_varying_type"
    );
}
#[test]
fn source_namespace_rejects_traversal_absolute_windows_and_symlinks() {
    for name in ["", "../a", "/a", "a//b", "a/./b", "a\\b", "a\0b"] {
        assert!(validate_path(name).is_err());
    }
    let project = Fixture::new();
    let outside = Fixture::new();
    outside.write("secret", b"private");
    std::os::unix::fs::symlink(
        outside.path().join("secret"),
        project.path().join("shaders/link"),
    )
    .unwrap();
    assert!(project.sources(None).stage("shaders/link").is_err());
}
#[test]
fn loose_package_shared_precedence_and_mutation_checks_use_opened_roots() {
    let project = Fixture::new();
    let shared = Fixture::new();
    shared.write("shaders/source", b"shared");
    project.write("scene.pkg", &package("shaders/source", b"package"));
    let mut sources = project.sources(Some(shared.path()));
    assert_eq!(sources.stage("shaders/source").unwrap().trim(), "package");
    project.write("shaders/source", b"loose");
    assert_eq!(sources.verify().unwrap_err().feature, "source_changed");
    let mut sources = project.sources(Some(shared.path()));
    assert_eq!(sources.stage("shaders/source").unwrap().trim(), "loose");
    std::fs::remove_file(project.path().join("shaders/source")).unwrap();
    assert!(sources.verify().is_err());
}
#[test]
fn package_truncation_escaping_offset_and_count_guards_remain() {
    let project = Fixture::new();
    let valid = package("shaders/a", b"payload");
    for end in 0..valid.len() {
        project.write("scene.pkg", &valid[..end]);
        assert!(
            Sources::open(
                project.path(),
                None,
                Instant::now() + Duration::from_secs(1)
            )
            .is_err(),
            "truncation{end}"
        );
    }
    let mut count = valid.clone();
    count[12..16].copy_from_slice(&16385u32.to_le_bytes());
    project.write("scene.pkg", &count);
    assert!(
        Sources::open(
            project.path(),
            None,
            Instant::now() + Duration::from_secs(1)
        )
        .is_err()
    );
    project.write("scene.pkg", &package("../a", b"x"));
    assert!(
        Sources::open(
            project.path(),
            None,
            Instant::now() + Duration::from_secs(1)
        )
        .is_err()
    );
    let mut range = valid;
    let offset = 16 + 4 + "shaders/a".len();
    range[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    project.write("scene.pkg", &range);
    assert!(
        Sources::open(
            project.path(),
            None,
            Instant::now() + Duration::from_secs(1)
        )
        .is_err()
    );
}
#[test]
fn include_cycle_depth_size_and_source_change_are_bounded() {
    let project = Fixture::new();
    project.write("shaders/a", b"#include \"b\"\n");
    project.write("shaders/b", b"#include \"a\"\n");
    assert_eq!(
        project
            .sources(None)
            .stage("shaders/a")
            .unwrap_err()
            .feature,
        "include_cycle"
    );
    for i in 0..18 {
        project.write(
            &format!("shaders/i{i}"),
            format!("#include \"i{}\"\n", i + 1).as_bytes(),
        );
    }
    project.write("shaders/i18", b"end");
    assert_eq!(
        project
            .sources(None)
            .stage("shaders/i0")
            .unwrap_err()
            .feature,
        "include_depth"
    );
    project.write("shaders/chunk", &vec![b' '; (1 << 19) + 1]);
    project.write("shaders/big", b"#include \"chunk\"\n#include \"chunk\"\n");
    assert_eq!(
        project
            .sources(None)
            .stage("shaders/big")
            .unwrap_err()
            .feature,
        "expanded_stage_bytes"
    );
    project.write("shaders/a", b"original");
    let mut sources = project.sources(None);
    sources.stage("shaders/a").unwrap();
    project.write("shaders/a", b"changed");
    assert_eq!(sources.verify().unwrap_err().feature, "source_changed");
}

#[test]
fn no_uniform_source_has_no_phantom_resource_blocks_and_compiles() {
    let input = prepare(&source(VERTEX, FRAGMENT)).unwrap();
    assert!(input.uniform_blocks.is_empty());
    let compiled = scene_shader_spike::compiler::compile(&input, CompilerRoute::NagaGlsl).unwrap();
    assert!(compiled.vertex.bindings.is_empty());
    assert!(compiled.fragment.bindings.is_empty());
}

#[test]
fn comment_examples_cannot_activate_includes_or_metadata() {
    let project = Fixture::new();
    project.write(
        "shaders/commented",
        b"/*\n#include \"missing\"\n*/\nvoid main(){}\n",
    );
    assert!(
        project
            .sources(None)
            .stage("shaders/commented")
            .unwrap()
            .contains("void main")
    );
    let raw = source(
        VERTEX,
        "/*\n// [COMBO] {\"combo\":\"BAD\",\"default\":1}\n*/\nvarying vec2 uv;void main(){gl_FragColor=vec4(uv,0.0,1.0);}",
    );
    assert!(!prepare(&raw).unwrap().discovered_combos.contains_key("BAD"));
}
#[test]
fn include_file_count_and_huge_pkg_entry_are_rejected_before_payload_read() {
    let project = Fixture::new();
    let mut includes = String::new();
    for i in 0..64 {
        project.write(&format!("shaders/f{i}"), b"const float x=1.0;\n");
        includes.push_str(&format!("#include \"f{i}\"\n"));
    }
    project.write("shaders/root", includes.as_bytes());
    assert_eq!(
        project
            .sources(None)
            .stage("shaders/root")
            .unwrap_err()
            .feature,
        "closure_files"
    );
    let mut bytes = package("shaders/a", b"x");
    let length = 16 + 4 + "shaders/a".len() + 4;
    bytes[length..length + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    project.write("scene.pkg", &bytes);
    assert!(
        Sources::open(
            project.path(),
            None,
            Instant::now() + Duration::from_secs(1)
        )
        .is_err()
    );
}
