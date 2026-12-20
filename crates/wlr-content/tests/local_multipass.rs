//! Public-loader local-graph controls. Literal pixels were fixed before candidate code.
#![cfg(target_os = "linux")]
#[path = "support/local_multipass.rs"]
pub mod controls;
#[path = "support/shader_host.rs"]
mod shader_host;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use wlr_content::shader::with_scene_shader_prefetch_threads;
use wlr_content::{
    AuthoredPass, ContentError, ImageEffect, PassContext, PassTexture, Scene, SceneLoadOptions,
    TextureAddress, TextureFilter, TextureSampling,
};

#[test]
fn local_graph_prefetch_serves_draws_ahead_of_prior_pass_outputs() {
    let fixture = controls::Fixture::new(&controls::Case::new(controls::Kind::Targets)).unwrap();
    shader_host::assert_prefetch_parity(
        |host| fixture.load(host, Instant::now() + Duration::from_secs(30)),
        Some("effects/local/effect.json pass3"),
    );
}

fn nearest_clamp(sampling: TextureSampling) {
    assert_eq!(sampling.address, TextureAddress::ClampToEdge);
    assert_eq!(
        [sampling.mag, sampling.min, sampling.mip],
        [TextureFilter::Nearest; 3]
    );
}

fn passes(scene: &Scene, image: usize) -> Vec<&AuthoredPass> {
    scene.images[image]
        .effects
        .iter()
        .map(|effect| match effect {
            ImageEffect::AuthoredPass(pass) => pass.as_ref(),
            _ => panic!("first-party graph has only authored draws"),
        })
        .collect()
}
fn floats<const N: usize>(bytes: &[u8], start: usize) -> [f32; N] {
    std::array::from_fn(|i| {
        let offset = start + i * 4;
        f32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    })
}

fn uniform_floats<const N: usize>(pass: &AuthoredPass, name: &str) -> [f32; N] {
    for block in &pass.pipeline.uniform_blocks {
        if let Some(field) = block.fields.iter().find(|field| field.name == name) {
            let bytes = &pass
                .uniforms
                .iter()
                .find(|uniform| uniform.binding == block.binding)
                .expect("prepared uniform block")
                .bytes;
            return floats(bytes, field.offset as usize);
        }
    }
    panic!("missing prepared uniform {name}")
}

fn resolution(pass: &AuthoredPass, slot: u32) -> [f32; 4] {
    uniform_floats(pass, &format!("g_Texture{slot}Resolution"))
}

fn positions(pass: &AuthoredPass) -> [[f32; 3]; 6] {
    let position = pass
        .pipeline
        .attributes
        .iter()
        .find(|attribute| attribute.name == "a_Position")
        .expect("linked a_Position input");
    let geometry = &pass.geometry;
    let attribute = geometry
        .attributes
        .iter()
        .find(|attribute| attribute.location == position.location)
        .expect("packed a_Position input");
    assert_eq!(attribute.components, 3);
    assert_eq!(geometry.vertex_count, 6);
    std::array::from_fn(|i| {
        floats(
            &geometry.bytes,
            i * geometry.stride as usize + attribute.offset as usize,
        )
    })
}
fn local_read(pass: &AuthoredPass, slot: u32, version: u32, extent: [u32; 2]) {
    let PassContext::LocalEffect(local) = pass.context else {
        panic!("expected local draw")
    };
    assert!(
        matches!(pass.textures.get(&slot),Some(PassTexture::LocalTarget{id,extent:actual,..}) if id.scope==local.scope && id.version==version && *actual==extent),
        "slot{slot} must read independent preceding version{version} extent{extent:?}"
    );
}
fn install(f: &controls::Fixture, graph: Value) -> Result<(), String> {
    let draws = graph["passes"].as_array().map_or(0, Vec::len);
    f.write(
        "effects/local/effect.json",
        &serde_json::to_vec(&graph).unwrap(),
    )?;
    let scene = json!({"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/source0.json","size":[2,2],"effects":[{"file":"effects/local/effect.json","passes":vec![json!({});draws]}]}]});
    f.write("scene.json", &serde_json::to_vec(&scene).unwrap())
}
fn unsupported(result: Result<Scene, ContentError>, feature: &str) {
    assert!(
        matches!(result,Err(ContentError::Unsupported{asset,feature:reason}) if asset.contains("effects/local/effect.json") && reason.contains(feature)),
        "expected explicit graph capability {feature}"
    );
}

#[test]
fn preregistered_literal_order_previous_resolution_and_crop_controls_are_nonvacuous() {
    controls::literals().unwrap();
    assert_eq!(controls::KINDS.len(), 20);
    assert_eq!(
        controls::KINDS
            .into_iter()
            .map(controls::Case::new)
            .filter(|case| case.wrong_of.is_some())
            .count(),
        5
    );
    // Source-pin output is evidence only, never an algorithm registry.
    assert_eq!(
        controls::ORACLE_PIN,
        "b3d7b4c6f2cce99f2f1b888600e6df217e8e34d42147adeb401cddf4e235a02b"
    );
    let mut digest = Sha256::new();
    for kind in controls::KINDS {
        let case = controls::Case::new(kind);
        assert_eq!(
            format!("{:x}", Sha256::digest(&case.expected)),
            case.expected_sha256()
        );
        digest.update(case.expected);
    }
    assert_eq!(
        format!("{:x}", digest.finalize()),
        "03c8232f934ce12c199b2631d652bef02084979ff0c362b4231bd962e73ae25d"
    );
}

/// Cancels at each successive poll on the loading thread until one lands inside
/// the local graph, and returns that poll's ordinal. Every cancelled load must
/// stop at the poll that observed it.
fn first_cancellation_inside_the_local_graph(prefetch_threads: usize) -> usize {
    let fixture = controls::Fixture::new(&controls::Case::new(controls::Kind::Targets)).unwrap();
    let metadata = wlr_content::load_project(fixture.root()).unwrap();
    let loader = std::thread::current().id();
    for checkpoint in 1..=1000 {
        let calls = AtomicUsize::new(0);
        // Prefetch helpers poll too; only the loading thread (planner, then
        // loader) is counted, and helpers see the cancellation once it flipped.
        let cancel = || {
            if std::thread::current().id() == loader {
                calls.fetch_add(1, Ordering::Relaxed) + 1 >= checkpoint
            } else {
                calls.load(Ordering::Relaxed) >= checkpoint
            }
        };
        let options = SceneLoadOptions {
            shader_host: &shader_host::InProcess,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &cancel,
        };
        let result = with_scene_shader_prefetch_threads(prefetch_threads, || {
            wlr_content::load_scene_with_options(fixture.root(), None, &metadata, &options)
        });
        assert_eq!(
            calls.load(Ordering::Relaxed),
            checkpoint,
            "poll {checkpoint}: preparation must stop at the first observed cancellation"
        );
        match result {
            Err(ContentError::Unsupported { asset, feature })
                if asset == "effects/local/effect.json" && feature.contains(": cancelled:") =>
            {
                return checkpoint;
            }
            Err(ContentError::Invalid { reason, .. }) if reason.contains("cancelled") => {}
            other => panic!("poll {checkpoint} must cancel preparation, got {other:?}"),
        }
    }
    panic!("no poll inside the local graph");
}

#[test]
fn cancellation_polled_inside_the_local_graph_ends_the_load_there() {
    // The loader alone, then the planner ahead of it: the planner reaches the
    // local graph before the loader and before the pool opens.
    let loader = first_cancellation_inside_the_local_graph(0);
    let planner = first_cancellation_inside_the_local_graph(2);
    assert!(
        planner < loader,
        "the planner polls inside the local graph first ({planner} vs {loader})"
    );
}

#[test]
fn malformed_local_graphs_refuse_before_attempting_a_worker() {
    let f = controls::Fixture::new(&controls::Case::new(controls::Kind::Targets)).unwrap();
    let worker = &shader_host::NoCompile;
    let ordinary = json!({"material":"materials/p.json"});
    for (graph, feature) in [
        (
            json!({"fbos":[{"name":"A","scale":1,"format":"rgba8888"},{"name":"A","scale":1,"format":"rgba8888"}],"passes":[ordinary.clone()]}),
            "local_target_duplicate",
        ),
        (
            json!({"passes":[{"material":"materials/p.json","target":"UNDECLARED"}]}),
            "local_target_unknown",
        ),
        (
            json!({"fbos":[{"name":"A","scale":1,"format":"rgba16f"}],"passes":[ordinary.clone()]}),
            "local_target_format",
        ),
        (
            json!({"fbos":[{"name":"A","scale":0,"format":"rgba8888"}],"passes":[ordinary.clone()]}),
            "local_target_scale",
        ),
        (
            json!({"fbos":[{"name":"A","scale":-1,"format":"rgba8888"}],"passes":[ordinary.clone()]}),
            "local_target_scale",
        ),
        (
            json!({"fbos":[{"name":"A","scale":"2","format":"rgba8888"}],"passes":[ordinary.clone()]}),
            "local_target_scale",
        ),
        (
            json!({"passes":vec![ordinary.clone();33]}),
            "effect_draw_count",
        ),
        (json!({"passes":[]}), "effect_draw_count"),
        (
            json!({"fbos":(0..17).map(|i|json!({"name":format!("T{i}"),"scale":1,"format":"rgba8888"})).collect::<Vec<_>>(),"passes":[ordinary.clone()]}),
            "local_target_count",
        ),
        (
            json!({"passes":[{"material":"materials/p.json","bind":[{"name":"previous","index":8}]}]}),
            "local_bind_slot",
        ),
        (
            json!({"passes":[{"material":"materials/p.json","bind":[{"name":"previous","index":0},{"name":"previous","index":0}]}]}),
            "local_bind_duplicate",
        ),
    ] {
        install(&f, graph).unwrap();
        unsupported(
            f.load(worker, Instant::now() + Duration::from_secs(2)),
            feature,
        );
    }
    install(&f, json!({"fbos":[{"name":"A","scale":1e-9,"format":"rgba8888"}],"passes":[{"material":"materials/p.json","target":"A"}]})).unwrap();
    assert!(
        matches!(f.load(worker, Instant::now() + Duration::from_secs(2)), Err(ContentError::Invalid { asset, reason }) if asset == "effects/local/effect.json" && reason.contains("extent"))
    );
    install(&f, json!({"passes":[ordinary.clone(),ordinary]})).unwrap();
    f.write("scene.json",br#"{"general":{"orthogonalprojection":{"width":2,"height":2}},"objects":[{"image":"models/source0.json","size":[2,2],"effects":[{"file":"effects/local/effect.json","passes":[{},{},{}]}]}]}"#).unwrap();
    unsupported(
        f.load(worker, Instant::now() + Duration::from_secs(2)),
        "instance_pass_count",
    );
    // JSON cannot represent infinity; a numeric overflow is rejected as JSON,
    // never accepted as a valid target scale or allowed to reach the worker.
    f.write("effects/local/effect.json", br#"{"fbos":[{"name":"A","scale":1e999,"format":"rgba8888"}],"passes":[{"material":"materials/p.json","target":"A"}]}"#).unwrap();
    assert!(
        matches!(f.load(worker, Instant::now() + Duration::from_secs(2)), Err(ContentError::Unsupported { asset, feature }) if asset == "effects/local/effect.json" && feature.contains("json"))
    );
}

#[test]
fn valid_native_payloads_exceed_aggregate_decoded_budget_without_a_worker() {
    let f = controls::Fixture::new(&controls::Case::new(controls::Kind::P)).unwrap();
    // One valid 4MiB payload reused by native objects: the first ones consume the
    // whole default budget exactly, the next image is refused. No short/compressed/
    // corrupt payload proxy.
    f.write(
        "materials/source0.tex",
        &controls::tex(
            [1024, 1024],
            [1024, 1024],
            &[23, 41, 67, 255].repeat(1024 * 1024),
        ),
    )
    .unwrap();
    let objects = usize::try_from(wlr_content::SCENE_CPU_DEFAULT_MIB / 4).unwrap() + 1;
    let object = json!({"image":"models/source0.json","size":[1024,1024]});
    f.write("scene.json",&serde_json::to_vec(&json!({"general":{"orthogonalprojection":{"width":1024,"height":1024}},"objects":vec![object;objects]})).unwrap()).unwrap();
    let result = wlr_content::load_scene(f.root(), None);
    assert!(
        matches!(result,Err(ContentError::Invalid{asset,reason}) if asset=="materials/source0.tex" && (reason.contains("budget")||reason.contains("decoded")) && !reason.contains("truncat")),
        "valid decoded aggregate must fail its budget, not missing data"
    );
}

#[test]
fn public_loader_prepares_versions_input_metadata_sourcecopy_and_scopes() -> Result<(), String> {
    let worker = &shader_host::InProcess;
    let deadline = Instant::now() + Duration::from_secs(100);
    for kind in controls::KINDS {
        controls::check(deadline)?;
        let case = controls::Case::new(kind);
        let fixture = controls::Fixture::new(&case)?;
        let scene = fixture
            .load(worker, deadline)
            .map_err(|e| format!("{}: {e}", case.label))?;
        for image in 0..scene.images.len() {
            let draws = passes(&scene, image);
            assert_eq!(draws.len(), case.draw_count(), "{} drawcount", case.label);
            assert_eq!(
                draws
                    .iter()
                    .filter(|draw| draw.source_copy.is_some())
                    .count(),
                1,
                "{} normalization count",
                case.label
            );
            for draw in &draws {
                if let PassContext::LocalEffect(local) = draw.context {
                    assert_eq!(local.output().unwrap().version, local.draw + 1);
                    nearest_clamp(local.output_sampling);
                    for input in draw.textures.values() {
                        if let PassTexture::LocalTarget {
                            id,
                            sampling,
                            anisotropy,
                            ..
                        } = input
                        {
                            assert_eq!(id.scope, local.scope);
                            assert!(id.version <= local.draw, "no future/feedback target read");
                            nearest_clamp(*sampling);
                            assert_eq!(*anisotropy, 1);
                        }
                    }
                } else {
                    assert!(matches!(
                        kind,
                        controls::Kind::P | controls::Kind::ReducedThenOrdinary
                    ));
                }
            }
            if matches!(
                kind,
                controls::Kind::Targets
                    | controls::Kind::Scopes
                    | controls::Kind::ScopesReverse
                    | controls::Kind::WrongPrevious
            ) {
                local_read(draws[0], 0, 0, [2, 2]);
                local_read(draws[1], 0, 1, [2, 2]);
                local_read(draws[2], 0, 2, [2, 2]);
                local_read(draws[3], 0, 3, [2, 2]);
                local_read(
                    draws[3],
                    2,
                    if kind == controls::Kind::WrongPrevious {
                        3
                    } else {
                        0
                    },
                    [2, 2],
                );
            }
            if matches!(
                kind,
                controls::Kind::Half
                    | controls::Kind::Quarter
                    | controls::Kind::HalfBindingResolution
                    | controls::Kind::QuarterBindingResolution
            ) {
                let reduced = if matches!(
                    kind,
                    controls::Kind::Quarter | controls::Kind::QuarterBindingResolution
                ) {
                    [1, 1]
                } else {
                    [2, 2]
                };
                assert_eq!(draws[0].output_extent, reduced);
                assert_eq!(draws[1].output_extent, [4, 4]);
                local_read(draws[0], 0, 0, [4, 4]);
                local_read(draws[1], 0, 1, reduced);
                local_read(draws[1], 2, 0, [4, 4]);
                assert_eq!(
                    resolution(draws[1], 0),
                    [
                        reduced[0] as f32,
                        reduced[1] as f32,
                        reduced[0] as f32,
                        reduced[1] as f32
                    ]
                );
                if matches!(
                    kind,
                    controls::Kind::HalfBindingResolution
                        | controls::Kind::QuarterBindingResolution
                ) {
                    assert_eq!(resolution(draws[1], 2), [4.; 4]);
                }
            }
            if matches!(
                kind,
                controls::Kind::Padded | controls::Kind::WrongRepeatedCrop
            ) {
                let copy = draws[0].source_copy.as_ref().unwrap();
                assert_eq!(copy.info.storage, [4, 2]);
                assert_eq!(copy.info.logical, [2, 2]);
                assert_eq!(draws[0].output_extent, [1, 1]);
                local_read(draws[0], 0, 0, [2, 2]);
                local_read(draws[1], 2, 0, [2, 2]);
            }
            if matches!(
                kind,
                controls::Kind::ReducedThenOrdinary | controls::Kind::ReducedThenLocal
            ) {
                assert_eq!(draws[0].output_extent, [2, 2]);
                assert_eq!(draws[0].source_copy.as_ref().unwrap().info.logical, [4, 4]);
                assert!(draws[1].source_copy.is_none());
                assert_eq!(resolution(draws[1], 0), [2.; 4]);
                if kind == controls::Kind::ReducedThenLocal {
                    let PassContext::LocalEffect(second) = draws[1].context else {
                        panic!("second local effect")
                    };
                    assert_eq!(second.draw, 0);
                    assert_eq!(second.ingress_extent, [2, 2]);
                    let PassContext::LocalEffect(first) = draws[0].context else {
                        panic!("first local effect")
                    };
                    assert_ne!(first.scope, second.scope);
                    assert_eq!(draws[1].output_extent, [2, 2]);
                    assert_eq!(draws[2].output_extent, [4, 4]);
                    local_read(draws[1], 0, 0, [2, 2]);
                } else {
                    assert_eq!(draws[1].output_extent, [4, 4]);
                }
            }
        }
    }
    Ok(())
}

#[test]
fn single_pass_vertex_effect_uses_pixel_quad_after_local_graph() -> Result<(), String> {
    assert_single_pass_pixel_quad_after_local_graph(
        br#"{"passes":[{"material":"materials/pixel-shift.json"}]}"#,
    )
}

#[test]
fn single_pass_with_empty_bind_uses_pixel_quad_after_local_graph() -> Result<(), String> {
    assert_single_pass_pixel_quad_after_local_graph(
        br#"{"passes":[{"material":"materials/pixel-shift.json","bind":[]}]}"#,
    )
}

fn assert_single_pass_pixel_quad_after_local_graph(effect_definition: &[u8]) -> Result<(), String> {
    let fixture = controls::Fixture::new(&controls::Case::new(controls::Kind::Half))?;
    // Both multipass draws read the MVP so the test can verify its identity upload.
    let projected_vertex = br#"
        attribute vec3 a_Position;
        attribute vec2 a_TexCoord;
        uniform mat4 g_ModelViewProjectionMatrix;
        varying vec2 uv;
        void main() {
            uv = a_TexCoord;
            gl_Position = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix);
        }
    "#;
    for shader in ["half", "combine"] {
        fixture.write(&format!("shaders/{shader}.vert"), projected_vertex)?;
    }
    fixture.write(
        "shaders/pixel-shift.vert",
        br#"
        attribute vec3 a_Position;
        attribute vec2 a_TexCoord;
        uniform mat4 g_ModelViewProjectionMatrix;
        varying vec2 uv;
        void main() {
            uv = a_TexCoord;
            vec3 position = a_Position;
            position.x += 1.0;
            gl_Position = mul(vec4(position, 1.0), g_ModelViewProjectionMatrix);
        }
        "#,
    )?;
    fixture.write(
        "shaders/pixel-shift.frag",
        br#"
        uniform sampler2D g_Texture0;
        uniform mat4 g_ModelViewProjectionMatrixInverse;
        varying vec2 uv;
        void main() {
            float texelWidth = 0.5 / g_ModelViewProjectionMatrixInverse[0][0];
            gl_FragColor = texSample2D(g_Texture0, uv + vec2(texelWidth, 0.0));
        }
        "#,
    )?;
    fixture.write(
        "materials/pixel-shift.json",
        br#"{"passes":[{"shader":"pixel-shift"}]}"#,
    )?;
    fixture.write("effects/pixel-shift/effect.json", effect_definition)?;
    let scene = json!({
        "general": {"orthogonalprojection": {"width": 4, "height": 4}},
        "objects": [{
            "image": "models/source0.json",
            "origin": [2, 2, 0],
            "size": [4, 4],
            "effects": [
                {"file": "effects/local/effect.json", "passes": [{}, {}]},
                {"file": "effects/pixel-shift/effect.json", "passes": [{}]}
            ]
        }]
    });
    fixture.write("scene.json", &serde_json::to_vec(&scene).unwrap())?;
    let scene = fixture
        .load(
            &shader_host::InProcess,
            Instant::now() + Duration::from_secs(40),
        )
        .map_err(|e| e.to_string())?;
    let draws = passes(&scene, 0);
    let [first, second, shifted] = draws.as_slice() else {
        panic!("expected two multipass draws followed by the pixel shift");
    };
    let clip = [
        [-1., 1., 0.],
        [-1., -1., 0.],
        [1., 1., 0.],
        [1., 1., 0.],
        [-1., -1., 0.],
        [1., -1., 0.],
    ];
    let diagonal = |scale| {
        [
            scale, 0., 0., 0., 0., scale, 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
        ]
    };
    let mvp = "g_ModelViewProjectionMatrix";
    for pass in [first, second] {
        assert!(matches!(pass.context, PassContext::LocalEffect(local) if !local.pixel_quad));
        assert_eq!(positions(pass), clip);
        assert_eq!(uniform_floats::<16>(pass, mvp), diagonal(1.));
    }
    local_read(second, 0, 1, [2, 2]);

    let PassContext::LocalEffect(local) = shifted.context else {
        panic!("expected the final draw to consume a local target");
    };
    assert_eq!(local.ingress_extent, [4, 4]);
    local_read(shifted, 0, 0, [4, 4]);
    assert_eq!(
        positions(shifted),
        clip.map(|[x, y, z]| [x * 2., y * 2., z])
    );
    assert_eq!(uniform_floats::<16>(shifted, mvp), diagonal(0.5));
    assert_eq!(
        uniform_floats::<16>(shifted, "g_ModelViewProjectionMatrixInverse"),
        diagonal(2.)
    );
    assert!(
        local.pixel_quad,
        "a forced-local single draw uses effect coordinates"
    );
    Ok(())
}

#[test]
fn active_previous_forward_crossscope_and_closed_sequence_reads_refuse() -> Result<(), String> {
    let worker = &shader_host::InProcess;
    let deadline = Instant::now() + Duration::from_secs(40);
    for (graph, bind_name, slot) in [
        (
            json!({"passes":[{"material":"materials/p.json","bind":[{"name":"previous","index":0}]}]}),
            "previous",
            0,
        ),
        (
            json!({"fbos":[{"name":"A","scale":1,"format":"rgba8888"}],"passes":[{"material":"materials/p.json","target":"A","bind":[{"name":"A","index":0}]}]}),
            "A",
            0,
        ),
        (
            json!({"fbos":[{"name":"A","scale":1,"format":"rgba8888"}],"passes":[{"material":"materials/p.json","target":"A","bind":[{"name":"OTHER_SCOPE","index":0}]}]}),
            "OTHER_SCOPE",
            0,
        ),
        (
            json!({"fbos":[{"name":"A","scale":1,"format":"rgba8888"}],"passes":[{"material":"materials/p.json","target":"A"},{"material":"materials/copy.json"},{"material":"materials/sum.json","bind":[{"name":"previous","index":2}]}]}),
            "previous",
            2,
        ),
    ] {
        let f = controls::Fixture::new(&controls::Case::new(controls::Kind::Targets))?;
        install(&f, graph)?;
        match f.load(worker, deadline) {
            Err(ContentError::Unsupported { asset, feature }) => {
                assert!(asset.contains("effects/local/effect.json") && asset.contains("pass"));
                assert!(
                    feature.contains(&format!("slot{slot}")) && feature.contains(bind_name),
                    "precise active-read diagnostic: {feature}"
                );
            }
            other => panic!("expected scoped active-read refusal, got {other:?}"),
        }
    }
    // A prior effect really wrote a target named A. A separately declared A in
    // the next effect must still be unreadable until that scope writes it.
    let f = controls::Fixture::new(&controls::Case::new(controls::Kind::ReducedThenLocal))?;
    f.write("effects/second/effect.json", br#"{"fbos":[{"name":"A","scale":1,"format":"rgba8888"}],"passes":[{"material":"materials/p.json","target":"A","bind":[{"name":"A","index":0}]},{"material":"materials/copy.json","bind":[{"name":"A","index":0}]}]}"#)?;
    match f.load(worker, deadline) {
        Err(ContentError::Unsupported { asset, feature }) => {
            assert!(asset.contains("effects/second/effect.json") && asset.contains("pass"));
            assert!(
                feature.contains("slot0")
                    && feature.contains('A')
                    && feature.contains("not yet written")
            );
        }
        other => panic!("expected genuine cross-effect scope refusal, got {other:?}"),
    }
    // An active previous opens on the FIRST targeted pass, including slot2.
    let f = controls::Fixture::new(&controls::Case::new(controls::Kind::Targets))?;
    install(
        &f,
        json!({"fbos":[{"name":"A","scale":1,"format":"rgba8888"}],"passes":[{"material":"materials/sum.json","target":"A","bind":[{"name":"previous","index":0},{"name":"previous","index":2}]},{"material":"materials/copy.json","bind":[{"name":"A","index":0}]}]}),
    )?;
    let scene = f.load(worker, deadline).map_err(|e| e.to_string())?;
    local_read(passes(&scene, 0)[0], 2, 0, [2, 2]);
    // Positive tiny target policy is max(1,floor(1/4))=1.
    let f = controls::Fixture::new(&controls::Case::new(controls::Kind::Targets))?;
    install(
        &f,
        json!({"fbos":[{"name":"A","scale":4,"format":"rgba8888"}],"passes":[{"material":"materials/p.json","target":"A"}]}),
    )?;
    f.write(
        "materials/source0.tex",
        &controls::tex([1, 1], [1, 1], &[10, 20, 30, 255]),
    )?;
    f.write("scene.json", br#"{"general":{"orthogonalprojection":{"width":1,"height":1}},"objects":[{"image":"models/source0.json","size":[1,1],"effects":[{"file":"effects/local/effect.json","passes":[{}]}]}]}"#)?;
    assert_eq!(
        passes(&f.load(worker, deadline).map_err(|e| e.to_string())?, 0)[0].output_extent,
        [1, 1]
    );
    Ok(())
}
