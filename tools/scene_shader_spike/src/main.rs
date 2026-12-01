use scene_shader_spike::{input, model::*, worker};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MATRIX_SHA: &str = "ebe793a5c222a58b882c6ffe1479845fae617e2468f0d367b0344edda15f04f4";
const BASELINE_SHA: &str = "8c9ff477e4f7faf15e83909192fbc0f2aaa9c5f6f2f64167bc8077c9af3fad51";

// Hardware bilinear's 1/256 subtexel steps are amplified by mask-driven UVs.
// Case 37 differed by 3 LSB from the CPU oracle (decision `render/hardware-bilinear-sampling`).
const WATER_HARDWARE_MAX_RGBA_ERROR: u8 = 3;

fn err(feature: &str, detail: impl Into<String>) -> SpikeError {
    SpikeError::new("job", feature, detail)
}
fn read_json(path: &Path, expected: Option<&str>) -> Result<Value, SpikeError> {
    let file = File::open(path).map_err(|e| err("input_open", e.to_string()))?;
    let meta = file
        .metadata()
        .map_err(|e| err("input_metadata", e.to_string()))?;
    if !meta.is_file() || meta.len() > worker::IPC_BYTES as u64 {
        return Err(err("input_bytes", "bounded regular JSON required"));
    }
    let mut bytes = Vec::new();
    file.take(worker::IPC_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| err("input_read", e.to_string()))?;
    if bytes.len() > worker::IPC_BYTES {
        return Err(err("input_bytes", "8 MiB"));
    }
    if expected.is_some_and(|sha| input::digest(&bytes) != sha) {
        return Err(err("input_sha256", "pinned metadata mismatch"));
    }
    serde_json::from_slice(&bytes).map_err(|e| err("input_json", e.to_string()))
}
fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str, SpikeError> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| err("input_field", key))
}
fn list<'a>(v: &'a Value, key: &str) -> Result<&'a [Value], SpikeError> {
    v.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| err("input_field", key))
}
fn assert_stamp(source: &SourceProgram, path: &str, expected: &Value) -> Result<(), SpikeError> {
    let stamp = source
        .closure
        .iter()
        .find(|s| s.path == path)
        .ok_or_else(|| err("admission_closure_path", path))?;
    if expected.get("source").and_then(Value::as_str) != Some(stamp.origin.as_str())
        || expected.get("sha256").and_then(Value::as_str) != Some(stamp.sha256.as_str())
        || expected.get("bytes").and_then(Value::as_u64) != Some(stamp.bytes as u64)
    {
        return Err(err("admission_source_mismatch", path));
    }
    Ok(())
}
fn admit_matrix(source: &SourceProgram, case: &Value, baseline: &Value) -> Result<(), SpikeError> {
    assert_stamp(source, "project.json", &case["project_source"])?;
    let scene = source
        .closure
        .iter()
        .find(|s| s.sha256 == case["scene_source"]["sha256"].as_str().unwrap_or(""))
        .ok_or_else(|| err("admission_scene", "scene digest"))?;
    assert_stamp(source, &scene.path, &case["scene_source"])?;
    assert_stamp(
        source,
        string(&baseline["result"], "asset")?,
        &case["definition_source"],
    )?;
    let overrides = list(case, "instance_overrides")?;
    if overrides.len() != 1 {
        return Err(err("admission_overrides", "one override"));
    }
    let constants = overrides[0]
        .get("constantshadervalues")
        .and_then(Value::as_object)
        .map(|v| {
            v.iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    if source.override_constants != constants {
        return Err(err("admission_constants", "authored values differ"));
    }
    let combos = overrides[0]
        .get("combos")
        .and_then(Value::as_object)
        .map(|v| {
            v.iter()
                .map(|(k, v)| {
                    Ok((
                        k.clone(),
                        v.as_i64()
                            .and_then(|n| i32::try_from(n).ok())
                            .ok_or_else(|| err("admission_combo_type", k))?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>, SpikeError>>()
        })
        .transpose()?
        .unwrap_or_default();
    if source.override_combos != combos {
        return Err(err("admission_combos", "authored values differ"));
    }
    let slots = overrides[0]
        .get("textures")
        .and_then(Value::as_array)
        .map(|v| {
            v.iter()
                .enumerate()
                .filter_map(|(i, v)| v.as_str().map(|s| (i as u32, s.to_owned())))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    if source.override_textures != slots {
        return Err(err("admission_texture_slots", "sparse slots differ"));
    }
    for material in list(case, "materials")? {
        let stamp = source
            .closure
            .iter()
            .find(|s| s.sha256 == material["source"]["sha256"].as_str().unwrap_or(""))
            .ok_or_else(|| err("admission_material", "material digest"))?;
        assert_stamp(source, &stamp.path, &material["source"])?;
        for pass in list(material, "passes")? {
            let shader = string(pass, "shader_label")?;
            for stage in ["vert", "frag"] {
                assert_stamp(
                    source,
                    &format!("shaders/{shader}.{stage}"),
                    &pass["stages"][stage]["source"],
                )?;
            }
        }
    }
    Ok(())
}
fn routes(value: &str) -> Result<Vec<CompilerRoute>, SpikeError> {
    match value {
        "a" => Ok(vec![CompilerRoute::NagaGlsl]),
        "b" => Ok(vec![CompilerRoute::ShadercSpirv]),
        "both" => Ok(vec![CompilerRoute::NagaGlsl, CompilerRoute::ShadercSpirv]),
        _ => Err(err("routes", "a, b, or both")),
    }
}
fn run_program(
    source: SourceProgram,
    routes: &[CompilerRoute],
    out: &Path,
    deadline: Instant,
    cancel: &worker::Cancellation,
) -> Result<(Vec<Value>, bool), SpikeError> {
    let exe = std::env::current_exe().map_err(|e| err("executable", e.to_string()))?;
    let mut results = Vec::new();
    let mut all = true;
    let mut semantic_digest = None;
    for route in routes {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            results.push(
                json!({"route":route,"status":"NOT_RUN","reason":"cancelled_or_job_deadline"}),
            );
            all = false;
            continue;
        }
        let request = CompileRequest {
            source: source.clone(),
            route: *route,
        };
        let mut record = worker::run_one(&exe, &request, out, deadline, cancel)?;
        if record.status == "cleanup_uncertain" {
            cancel.request_stop();
        }
        let mut details = Value::Null;
        if let Some(response) = record.response.take() {
            if let Some(pipeline) = &response.pipeline {
                let semantic_plan_sha256 = input::digest(
                    &serde_json::to_vec(pipeline)
                        .map_err(|e| err("semantic_plan_json", e.to_string()))?,
                );
                if let Some(previous) = &semantic_digest {
                    if previous != &semantic_plan_sha256 {
                        return Err(err(
                            "semantic_input_mismatch",
                            "A/B normalized inputs differ",
                        ));
                    }
                } else {
                    semantic_digest = Some(semantic_plan_sha256);
                }
            }
            details = json!({"peak_rss_kib":response.peak_rss_kib,"pipeline":response.pipeline.as_ref().map(|p|json!({"source_sha256":p.source_sha256,"attributes":p.attributes,"varyings":p.varyings,"uniform_blocks":p.uniform_blocks,"samplers":p.samplers,"combos":p.combos,"discovered_combos":p.discovered_combos,"closure":p.closure})),"result":match &response.result{
                Ok(p)=>json!({"status":"PASS","elapsed_micros":p.elapsed_micros,"vertex":{"wgsl_sha256":input::digest(p.vertex.wgsl.as_bytes()),"entry":p.vertex.entry_point,"bindings":p.vertex.bindings,"inputs":p.vertex.inputs,"outputs":p.vertex.outputs},"fragment":{"wgsl_sha256":input::digest(p.fragment.wgsl.as_bytes()),"entry":p.fragment.entry_point,"bindings":p.fragment.bindings,"inputs":p.fragment.inputs,"outputs":p.fragment.outputs}}),
                Err(e)=>json!({"status":"FAIL","error":e})}});
        }
        all &= record.status == "compile_pass";
        results.push(json!({"worker":record,"details":details}));
    }
    Ok((results, all))
}
fn synthetic_sources() -> Vec<SourceProgram> {
    let vertex = "attribute vec3 a_Position; attribute vec2 a_TexCoord; varying vec2 v_Uv; void main(){gl_Position=vec4(a_Position,1.0);v_Uv=a_TexCoord;}";
    let programs = [
        (
            "arbitrary-copper",
            "varying vec2 v_Uv; void main(){gl_FragColor=vec4(v_Uv,0.2,1.0);}",
        ),
        (
            "arbitrary-copper-mutated",
            "varying vec2 v_Uv; void main(){gl_FragColor=vec4(1.0-v_Uv,0.8,1.0);}",
        ),
        (
            "unrelated-new-name",
            "varying vec2 v_Uv; void main(){gl_FragColor=vec4(v_Uv.x*v_Uv.y,v_Uv.x,0.4,1.0);}",
        ),
    ];
    programs
        .into_iter()
        .map(|(label, fragment)| SourceProgram {
            label: label.into(),
            vertex: vertex.into(),
            fragment: fragment.into(),
            material_constants: BTreeMap::new(),
            override_constants: BTreeMap::new(),
            material_combos: BTreeMap::new(),
            override_combos: BTreeMap::new(),
            material_textures: BTreeMap::new(),
            override_textures: BTreeMap::new(),
            closure: Vec::new(),
        })
        .collect()
}
fn job(args: &[String]) -> Result<bool, SpikeError> {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(worker::JOB_SECONDS);
    let cancel = worker::Cancellation::install()?;
    let (mode, out, selected) = match args {
        [mode, out, route] if mode == "synthetic" => {
            (mode.as_str(), PathBuf::from(out), routes(route)?)
        }
        [mode, _, _, out, route] if mode == "corpus" => {
            (mode.as_str(), PathBuf::from(out), routes(route)?)
        }
        _ => {
            return Err(err(
                "usage",
                "synthetic OUT a|b|both OR corpus BASELINE MATRIX OUT a|b|both",
            ));
        }
    };
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&out)
        .map_err(|e| err("job_output_new", e.to_string()))?;
    let mut reports = Vec::new();
    let mut all = true;
    if mode == "synthetic" {
        for source in synthetic_sources() {
            let label = source.label.clone();
            let (results, pass) = run_program(source, &selected, &out, deadline, &cancel)?;
            all &= pass;
            reports.push(json!({"label":label,"branches":results}));
        }
    } else {
        let baseline = read_json(Path::new(&args[1]), Some(BASELINE_SHA))?;
        let matrix = read_json(Path::new(&args[2]), Some(MATRIX_SHA))?;
        let cases = list(&matrix, "entries")?;
        if cases.len() != 6 {
            return Err(err("matrix_count", "six pinned cases required"));
        }
        for case in cases {
            let label = string(case, "case_id")?;
            if cancel.is_cancelled() || Instant::now() >= deadline {
                all = false;
                reports.push(
                    json!({"label":label,"status":"NOT_RUN","reason":"cancelled_or_job_deadline"}),
                );
                continue;
            }
            let baseline = list(&baseline, "entries")?
                .iter()
                .find(|e| e["case_id"].as_str() == Some(label))
                .ok_or_else(|| err("baseline_case", "missing selected case"))?;
            let argv = list(baseline, "argv")?;
            let shared = argv
                .last()
                .and_then(Value::as_str)
                .ok_or_else(|| err("baseline_shared", "missing shared path"))?;
            let mut sources = match input::Sources::open(
                Path::new(string(baseline, "private_project_path")?),
                Some(Path::new(shared)),
                deadline,
            ) {
                Ok(v) => v,
                Err(e) => {
                    all = false;
                    reports.push(json!({"label":label,"status":"INPUT_FAIL","error":e}));
                    continue;
                }
            };
            let effect = string(&baseline["result"], "asset")?;
            let source =
                match input::load_effect_at(&mut sources, effect, label, 0, 0).and_then(|s| {
                    admit_matrix(&s, case, baseline)?;
                    Ok(s)
                }) {
                    Ok(v) => v,
                    Err(e) => {
                        all = false;
                        reports.push(json!({"label":label,"status":"INPUT_FAIL","error":e}));
                        continue;
                    }
                };
            let (results, pass) = run_program(source, &selected, &out, deadline, &cancel)?;
            let closure_after = sources.verify();
            all &= pass && closure_after.is_ok();
            reports.push(json!({"label":label,"selector":{"object_index":0,"effect_index":0},"branches":results,"closure_after":closure_after}));
        }
    }
    let report = json!({"schema_version":1,"mode":mode,"compiled_features":{"shaderc_backend":cfg!(feature="shaderc-backend"),"gpu":cfg!(feature="gpu")},"runtime_profile":{"per_program_seconds":worker::PROGRAM_SECONDS,"job_seconds":worker::JOB_SECONDS,"address_limit_bytes":worker::ADDRESS_BYTES,"ipc_bytes":worker::IPC_BYTES,"note":"Initial unmeasured profile. RLIMIT_AS is not RSS quota; native compiler build cost is separate."},"elapsed_millis":start.elapsed().as_millis(),"compile_all_pass":all,"runtime_rendering":"NOT_RUN","reports":reports});
    let bytes =
        serde_json::to_vec_pretty(&report).map_err(|e| err("report_json", e.to_string()))?;
    let path = out.join("report.json");
    worker::write_private(&path, &bytes)?;
    println!("{}", path.display());
    Ok(all)
}
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = if let [flag, manifest, sha, out] = args.as_slice()
        && flag == "gpu"
    {
        gpu_job(Path::new(manifest), sha, Path::new(out))
    } else if let [flag, config, out] = args.as_slice()
        && flag == "freeze"
    {
        freeze(Path::new(config), Path::new(out))
    } else if let [flag, directory] = args.as_slice()
        && flag == "--worker"
    {
        worker::child_main(Path::new(directory)).map(|()| true)
    } else {
        job(&args)
    };
    match result {
        Ok(true) => (),
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
}

#[cfg(not(feature = "gpu"))]
fn gpu_job(_: &Path, _: &str, _: &Path) -> Result<bool, SpikeError> {
    Err(err(
        "gpu_feature_disabled",
        "build the explicit gpu feature; no fallback",
    ))
}

#[cfg(feature = "gpu")]
fn gpu_job(path: &Path, sha: &str, out: &Path) -> Result<bool, SpikeError> {
    gpu_cli::run(path, sha, out)
}

#[cfg(feature = "gpu")]
mod gpu_cli {
    use super::*;
    use scene_shader_spike::{gpu, oracle};

    #[derive(serde::Deserialize)]
    struct Manifest {
        schema_version: u32,
        status: String,
        gpu_status: String,
        fixtures: Vec<Packet>,
        mutation_witnesses: Vec<Witness>,
    }
    #[derive(serde::Deserialize)]
    struct Packet {
        label: String,
        intent: FixtureIntent,
        texture_assignment: TextureAssignment,
        program_response: PathBuf,
        program_response_sha256: String,
        program_route: CompilerRoute,
        normalized_source_sha256: String,
        closure: Vec<SourceStamp>,
        uniform_audit: Vec<UniformAudit>,
        input: gpu::ProbeInput,
        fixture: oracle::OracleFixture,
        admission: Admission,
    }
    #[derive(serde::Deserialize)]
    struct UniformAudit {
        stage: Stage,
        binding: u32,
        name: String,
        material_identifier: Option<String>,
        resolved_source_value: Option<ConstantValue>,
        uploaded_value: ConstantValue,
    }
    #[derive(serde::Deserialize)]
    struct Admission {
        max_rgba_error: u8,
        raw_alpha_exact_at_texel_center: bool,
        composite_alpha_same_bound: bool,
    }
    #[derive(serde::Deserialize)]
    struct Witness {
        reference: String,
        mutation: String,
        max_rgb_separation: u8,
        minimum: u8,
    }

    fn decode<T: serde::de::DeserializeOwned>(
        value: Value,
        feature: &str,
    ) -> Result<T, SpikeError> {
        serde_json::from_value(value).map_err(|e| err(feature, e.to_string()))
    }

    fn preflight(packet: &Packet) -> Result<CompiledProgram, SpikeError> {
        let response: CompileResponse = decode(
            read_json(
                &packet.program_response,
                Some(&packet.program_response_sha256),
            )?,
            "gpu_response",
        )?;
        let program = response.result?;
        let plan = response
            .pipeline
            .ok_or_else(|| err("gpu_pipeline", "missing normalized plan"))?;
        if program.route != CompilerRoute::NagaGlsl
            || packet.program_route != CompilerRoute::NagaGlsl
        {
            return Err(err("gpu_route", "this packet admits A only"));
        }
        if plan.source_sha256 != packet.normalized_source_sha256 || plan.closure != packet.closure {
            return Err(err("gpu_provenance", "frozen plan/source closure mismatch"));
        }
        let fixture = &packet.fixture;
        let input = &packet.input;
        if !matches!((input.width, input.height), (17, 13) | (31, 19))
            || fixture.label != packet.label
            || fixture.vertices != oracle::fullscreen_vertices()
            || fixture.mip_count != 1
            || fixture.lod != 0
            || input.background.as_ref() != Some(&fixture.background)
        {
            return Err(err(
                "gpu_fixture_profile",
                "extent/label/vertices/background/LOD mismatch",
            ));
        }
        for image in [
            &fixture.source,
            &fixture.background,
            &fixture.raw_expected,
            &fixture.composite_expected,
        ] {
            image
                .validate()
                .map_err(|e| err("gpu_fixture_image", e.to_string()))?;
        }
        for image in [
            &fixture.background,
            &fixture.raw_expected,
            &fixture.composite_expected,
        ] {
            if (image.width, image.height) != (input.width, input.height) {
                return Err(err("gpu_fixture_extent", "output expected extent mismatch"));
            }
        }
        let swapped = packet.texture_assignment == TextureAssignment::SwapSourceMask;
        let source_extent = if swapped {
            (7, 5)
        } else {
            (input.width, input.height)
        };
        if (fixture.source.width, fixture.source.height) != source_extent {
            return Err(err(
                "gpu_fixture_extent",
                "actual source slot extent mismatch",
            ));
        }
        let mut textures = BTreeMap::from([(0, (fixture.source.clone(), fixture.source_profile))]);
        let (bound, exact_alpha) = match &fixture.oracle {
            oracle::FixtureOracle::Edge { .. } => {
                if swapped || fixture.mask.is_some() || fixture.mask_profile.is_some() {
                    return Err(err("gpu_fixture_edge", "edge has no mask/swap"));
                }
                (1, true)
            }
            oracle::FixtureOracle::Water {
                vertex, varyings, ..
            } => {
                if swapped && !matches!(packet.intent, FixtureIntent::Diagnostic) {
                    return Err(err("gpu_fixture_swap", "diagnostic only"));
                }
                let mask = fixture
                    .mask
                    .as_ref()
                    .ok_or_else(|| err("gpu_fixture_mask", "missing"))?;
                mask.validate()
                    .map_err(|e| err("gpu_fixture_mask", e.to_string()))?;
                let extent = if swapped {
                    (input.width, input.height)
                } else {
                    (7, 5)
                };
                if (mask.width, mask.height) != extent
                    || varyings.len() != (input.width * input.height) as usize
                    || vertex.texture1_resolution[0] != 7.
                    || vertex.texture1_resolution[1] != 5.
                {
                    return Err(err(
                        "gpu_fixture_mask",
                        "physical extent or output varying count mismatch",
                    ));
                }
                textures.insert(
                    1,
                    (
                        mask.clone(),
                        fixture
                            .mask_profile
                            .ok_or_else(|| err("gpu_fixture_mask", "sampling profile missing"))?,
                    ),
                );
                (WATER_HARDWARE_MAX_RGBA_ERROR, false)
            }
        };
        if packet.admission.max_rgba_error != bound
            || packet.admission.raw_alpha_exact_at_texel_center != exact_alpha
            || !packet.admission.composite_alpha_same_bound
            || input.textures != textures
        {
            return Err(err(
                "gpu_fixture_admission",
                "frozen textures or fixed QA bounds mismatch",
            ));
        }
        let mut expected_vertices = Vec::new();
        for vertex in &fixture.vertices {
            for value in vertex.position.iter().chain(vertex.tex_coord.iter()) {
                expected_vertices.extend_from_slice(&value.to_le_bytes());
            }
        }
        if input.vertex_bytes != expected_vertices
            || input.vertex_stride != 20
            || input.vertex_count != 6
        {
            return Err(err(
                "gpu_fixture_vertices",
                "explicit profile bytes/stride/count mismatch",
            ));
        }
        let mut expected_buffers = BTreeMap::new();
        let mut seen = std::collections::BTreeSet::new();
        for block in &plan.uniform_blocks {
            let mut block = block.clone();
            for field in &mut block.fields {
                let matches: Vec<_> = packet
                    .uniform_audit
                    .iter()
                    .enumerate()
                    .filter(|(_, a)| {
                        a.stage == block.stage && a.binding == block.binding && a.name == field.name
                    })
                    .collect();
                if matches.len() != 1 {
                    return Err(err("gpu_uniform_audit", "missing or duplicate field"));
                }
                let (index, audit) = matches[0];
                seen.insert(index);
                if audit.resolved_source_value != field.value
                    || audit.material_identifier != field.material
                    || (matches!(packet.intent, FixtureIntent::Authored)
                        && field
                            .value
                            .as_ref()
                            .is_some_and(|v| v != &audit.uploaded_value))
                {
                    return Err(err("gpu_uniform_audit", &field.name));
                }
                field.value = Some(audit.uploaded_value.clone());
            }
            expected_buffers.insert(
                block.binding,
                scene_shader_spike::frontend::pack_uniform_block(&block, &BTreeMap::new())?,
            );
        }
        if seen.len() != packet.uniform_audit.len() || expected_buffers != input.uniform_bytes {
            return Err(err(
                "gpu_uniform_bytes",
                "uploaded buffers do not match source-bound audit",
            ));
        }
        gpu::admit_probe(&program, input)?;
        Ok(program)
    }

    fn driver_request<T>(
        stopped: &mut bool,
        request: impl FnOnce() -> Result<T, SpikeError>,
    ) -> Result<T, SpikeError> {
        if *stopped {
            return Err(err(
                "gpu_window_stopped",
                "first driver failure already ended the window",
            ));
        }
        let result = request();
        *stopped |= result.is_err();
        result
    }

    pub(super) fn run(path: &Path, sha: &str, out: &Path) -> Result<bool, SpikeError> {
        if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(err("gpu_manifest_sha", "exact SHA256 required"));
        }
        let manifest: Manifest = decode(read_json(path, Some(sha))?, "gpu_manifest")?;
        if manifest.schema_version != 1
            || manifest.status != "CPU_FIXTURE_FROZEN"
            || manifest.gpu_status != "NOT_RUN"
            || manifest.fixtures.is_empty()
            || manifest.fixtures.len() > 128
            || manifest.mutation_witnesses.len() > 128
        {
            return Err(err(
                "gpu_manifest_profile",
                "bounded CPU frozen packet required",
            ));
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(out)
            .map_err(|e| err("gpu_new_output", e.to_string()))?;
        let cancel = worker::Cancellation::install()?;
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut labels = std::collections::BTreeSet::new();
        let mut all = true;
        let mut reports = Vec::new();
        let mut captures = BTreeMap::new();
        // Admit the entire input batch before the first possible driver access.
        let programs: Vec<_> = manifest
            .fixtures
            .iter()
            .map(|p| {
                if p.label.len() > 128 || !labels.insert(p.label.clone()) {
                    Err(err("gpu_fixture_label", "bounded unique labels required"))
                } else {
                    preflight(p)
                }
            })
            .collect();
        // A slot-swap is a named negative against the ORIGINAL expected image.
        // Keep both image bytes and uniform bytes identical except for slot data.
        for mutant in manifest
            .fixtures
            .iter()
            .filter(|p| p.texture_assignment == TextureAssignment::SwapSourceMask)
        {
            let links: Vec<_> = manifest
                .mutation_witnesses
                .iter()
                .filter(|w| w.mutation == mutant.label)
                .collect();
            if links.len() != 1 {
                return Err(err(
                    "gpu_swap_reference",
                    "exactly one original reference required",
                ));
            }
            let original = manifest
                .fixtures
                .iter()
                .find(|p| p.label == links[0].reference)
                .ok_or_else(|| err("gpu_swap_reference", "missing original"))?;
            let slots_match = match (
                original.input.textures.get(&0),
                original.input.textures.get(&1),
                mutant.input.textures.get(&0),
                mutant.input.textures.get(&1),
            ) {
                (Some((a, ap)), Some((b, bp)), Some((x, xp)), Some((y, yp))) => {
                    a == y && b == x && ap == xp && bp == yp
                }
                _ => false,
            };
            if original.texture_assignment != TextureAssignment::Original
                || !slots_match
                || original.program_response_sha256 != mutant.program_response_sha256
                || original.input.uniform_bytes != mutant.input.uniform_bytes
                || original.input.vertex_bytes != mutant.input.vertex_bytes
                || (original.input.width, original.input.height)
                    != (mutant.input.width, mutant.input.height)
            {
                return Err(err(
                    "gpu_swap_reference",
                    "requires exact original images swapped, unchanged per-slot policies/uniforms/program/geometry",
                ));
            }
        }
        let mut driver_stopped = false;
        for (index, (packet, program)) in manifest.fixtures.iter().zip(programs).enumerate() {
            if driver_stopped {
                all = false;
                reports.push(json!({"label":packet.label,"result":{"status":"NOT_RUN","reason":"first driver failure ended this window"}}));
                continue;
            }
            let result = (|| -> Result<Value, SpikeError> {
                let program = program?;
                if cancel.is_cancelled() || Instant::now() >= deadline {
                    return Err(err(
                        "gpu_job_deadline_or_cancelled",
                        "before driver request",
                    ));
                }
                // This can block in the driver: the separately admitted outer profile is required.
                let result =
                    driver_request(&mut driver_stopped, || gpu::probe(&program, &packet.input))?;
                let raw = oracle::compare_images(
                    &result.raw,
                    &packet.fixture.raw_expected,
                    oracle::PixelAdmission {
                        max_rgba_error: packet.admission.max_rgba_error,
                        alpha: if packet.admission.raw_alpha_exact_at_texel_center {
                            oracle::AlphaAdmission::Exact
                        } else {
                            oracle::AlphaAdmission::SameBound
                        },
                    },
                )
                .map_err(|e| err("gpu_raw_comparison", e.to_string()))?;
                let composite = oracle::compare_images(
                    result
                        .composite
                        .as_ref()
                        .ok_or_else(|| err("gpu_composite", "missing capture"))?,
                    &packet.fixture.composite_expected,
                    oracle::PixelAdmission {
                        max_rgba_error: packet.admission.max_rgba_error,
                        alpha: oracle::AlphaAdmission::SameBound,
                    },
                )
                .map_err(|e| err("gpu_composite_comparison", e.to_string()))?;
                let response_after = read_json(
                    &packet.program_response,
                    Some(&packet.program_response_sha256),
                );
                let passed = raw.mismatching_channels == 0
                    && composite.mismatching_channels == 0
                    && response_after.is_ok();
                all &= passed;
                captures.insert(packet.label.clone(), result.raw.clone());
                let capture_path = out.join(format!("capture-{index:03}.json"));
                let bytes = serde_json::to_vec(&result)
                    .map_err(|e| err("gpu_capture_json", e.to_string()))?;
                worker::write_private(&capture_path, &bytes)?;
                Ok(
                    json!({"status":if passed{"PASS"}else{"FAIL"},"raw":raw,"composite":composite,"response_after":response_after.map(|_|()),"capture":capture_path,"capture_sha256":input::digest(&bytes),"adapter":result.adapter,"elapsed_micros":result.elapsed_micros}),
                )
            })();
            let response_binding_after = read_json(
                &packet.program_response,
                Some(&packet.program_response_sha256),
            )
            .map(|_| ());
            all &= response_binding_after.is_ok();
            match result {
                Ok(result) => reports.push(json!({"label":packet.label,"result":result,"response_binding_after":response_binding_after})),
                Err(error) => {
                    all = false;
                    reports.push(
                        json!({"label":packet.label,"result":{"status":"FAIL","error":error},"response_binding_after":response_binding_after}),
                    );
                }
            }
        }
        let mut witnesses = Vec::new();
        for witness in &manifest.mutation_witnesses {
            let separation = match (
                captures.get(&witness.reference),
                captures.get(&witness.mutation),
            ) {
                (Some(a), Some(b)) if (a.width, a.height) == (b.width, b.height) => Some(
                    a.rgba
                        .iter()
                        .zip(&b.rgba)
                        .enumerate()
                        .filter(|(i, _)| i % 4 != 3)
                        .map(|(_, (&a, &b))| a.abs_diff(b))
                        .max()
                        .unwrap_or(0),
                ),
                _ => None,
            };
            let original_expected = manifest
                .fixtures
                .iter()
                .find(|p| p.label == witness.reference)
                .map(|p| &p.fixture.raw_expected);
            let negative_comparison = match (captures.get(&witness.mutation), original_expected) {
                (Some(actual), Some(expected)) => oracle::compare_images(
                    actual,
                    expected,
                    oracle::PixelAdmission {
                        max_rgba_error: WATER_HARDWARE_MAX_RGBA_ERROR,
                        alpha: oracle::AlphaAdmission::SameBound,
                    },
                )
                .ok(),
                _ => None,
            };
            let rejects_original = negative_comparison.as_ref().is_some_and(|c| {
                c.max_abs[..3]
                    .iter()
                    .any(|&v| v > WATER_HARDWARE_MAX_RGBA_ERROR)
            });
            let passed = witness.minimum == 8
                && witness.max_rgb_separation >= 8
                && separation.is_some_and(|v| v >= 8)
                && rejects_original;
            all &= passed;
            witnesses.push(json!({"reference":witness.reference,"mutation":witness.mutation,"cpu_separation":witness.max_rgb_separation,"gpu_separation":separation,"mutation_vs_original_expected":negative_comparison,"negative_admission":if rejects_original{"PASS"}else{"FAIL"},"status":if passed{"PASS"}else{"FAIL"}}));
        }
        let unchanged = read_json(path, Some(sha));
        all &= unchanged.is_ok();
        let report = json!({"schema_version":1,"mode":"A_GPU_FROZEN","all_pass":all,"frozen_manifest_sha256":sha,"manifest_after":unchanged.map(|_|()),"driver_limits":{"scope":"root-admitted initial external operator profile required; not applied by this CLI","outer_wall_seconds":120,"outer_sampled_rss_guard_bytes":2147483648u64,"sampled_rss_is_hard_quota":false,"compiler_address_limit_reused":false,"between_case_deadline_seconds":90,"in_driver_timeout_enforced_here":false},"reports":reports,"mutation_witnesses":witnesses});
        worker::write_private(
            &out.join("report.json"),
            &serde_json::to_vec_pretty(&report)
                .map_err(|e| err("gpu_report_json", e.to_string()))?,
        )?;
        Ok(all)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn malformed_manifest_digest_is_rejected_before_any_io_or_driver() {
            assert_eq!(
                run(
                    Path::new("not-read"),
                    "not-sha256",
                    Path::new("not-created")
                )
                .unwrap_err()
                .feature,
                "gpu_manifest_sha"
            );
        }

        #[test]
        fn frozen_packet_requires_typed_inputs_and_admission_before_driver() {
            let incomplete = json!({"schema_version":1,"status":"CPU_FIXTURE_FROZEN","gpu_status":"NOT_RUN","fixtures":[{"label":"malformed"}],"mutation_witnesses":[]});
            assert_eq!(
                decode::<Manifest>(incomplete, "gpu_manifest")
                    .err()
                    .unwrap()
                    .feature,
                "gpu_manifest"
            );
        }

        #[test]
        fn first_driver_error_prevents_a_second_request_without_gpu() {
            let mut stopped = false;
            let mut calls = 0;
            let first = driver_request::<()>(&mut stopped, || {
                calls += 1;
                Err(err("fake_driver_error", "CPU control"))
            });
            assert_eq!(first.unwrap_err().feature, "fake_driver_error");
            let second = driver_request(&mut stopped, || {
                calls += 1;
                Ok(())
            });
            assert_eq!(second.unwrap_err().feature, "gpu_window_stopped");
            assert_eq!(calls, 1);
        }
    }
}

// CPU-only fixture freezing. Oracle role and parameter values are explicit test
// inputs, never selected by the authored program's filename or fingerprint.
#[derive(serde::Deserialize)]
struct FreezeConfig {
    cases: Vec<FreezeCase>,
    mutation_pairs: Vec<MutationPair>,
}
#[derive(serde::Deserialize)]
struct FreezeCase {
    label: String,
    response: PathBuf,
    response_sha256: String,
    width: u32,
    height: u32,
    source_pattern: SourcePattern,
    mask_pattern: MaskPattern,
    position_attribute: String,
    tex_coord_attribute: String,
    intent: FixtureIntent,
    /// Explicit test oracle semantic -> actual uniform identifier, reviewed with raw source.
    parameter_uniforms: BTreeMap<String, String>,
    /// Explicit diagnostic changes are frozen independently from source defaults.
    uniform_values: BTreeMap<String, ConstantValue>,
    #[serde(default)]
    texture_assignment: TextureAssignment,
    oracle: FreezeOracle,
}
#[derive(Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
enum TextureAssignment {
    #[default]
    Original,
    SwapSourceMask,
}
#[derive(serde::Deserialize, serde::Serialize)]
enum FixtureIntent {
    Authored,
    Diagnostic,
}
#[derive(serde::Deserialize)]
enum SourcePattern {
    Asymmetric,
    Constant([u8; 4]),
    Horizontal,
    Vertical,
    ChromaticOpposed,
}
#[derive(serde::Deserialize)]
enum MaskPattern {
    Zero,
    One,
    Half,
    Spatial,
}
#[derive(serde::Deserialize)]
enum FreezeOracle {
    Edge {
        params: scene_shader_spike::oracle::EdgeParams,
        profile: scene_shader_spike::oracle::SampleProfile,
    },
    Water {
        params: scene_shader_spike::oracle::WaterFixtureParams,
    },
}
#[derive(serde::Deserialize)]
struct MutationPair {
    reference: String,
    mutation: String,
}

fn fixture_source(
    width: u32,
    height: u32,
    pattern: &SourcePattern,
) -> Result<scene_shader_spike::oracle::RgbaImage, SpikeError> {
    use scene_shader_spike::oracle::RgbaImage;
    if !matches!((width, height), (17, 13) | (31, 19)) {
        return Err(err(
            "fixture_dimensions",
            "admitted profiles are17x13 and31x19",
        ));
    }
    if matches!(pattern, SourcePattern::Asymmetric) {
        return scene_shader_spike::oracle::diagnostic_image(width, height)
            .map_err(|e| err("fixture_image", e.to_string()));
    }
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let horizontal = (x * 255 / (width - 1)) as u8;
            let vertical = (y * 255 / (height - 1)) as u8;
            let alpha = [0, 64, 128, 255][((x + 3 * y) % 4) as usize];
            let pixel = match pattern {
                SourcePattern::Constant(p) => *p,
                SourcePattern::Horizontal => [horizontal, 255 - horizontal, horizontal / 2, alpha],
                SourcePattern::Vertical => [vertical, 255 - vertical, vertical / 2, alpha],
                SourcePattern::ChromaticOpposed => [horizontal, 255 - horizontal, vertical, alpha],
                SourcePattern::Asymmetric => unreachable!(),
            };
            rgba.extend_from_slice(&pixel);
        }
    }
    Ok(RgbaImage {
        width,
        height,
        rgba,
    })
}
fn fixture_mask(pattern: &MaskPattern) -> scene_shader_spike::oracle::RgbaImage {
    let mut rgba = Vec::with_capacity(7 * 5 * 4);
    for y in 0..5 {
        for x in 0..7 {
            let r = match pattern {
                MaskPattern::Zero => 0,
                MaskPattern::One => 255,
                MaskPattern::Half => 128,
                MaskPattern::Spatial => ((x * 53 + y * 97 + 19) % 256) as u8,
            };
            rgba.extend_from_slice(&[r, 255 - r, 37, 255]);
        }
    }
    scene_shader_spike::oracle::RgbaImage {
        width: 7,
        height: 5,
        rgba,
    }
}

fn mapped<'a>(
    values: &'a BTreeMap<String, ConstantValue>,
    mapping: &BTreeMap<String, String>,
    semantic: &str,
) -> Result<&'a ConstantValue, SpikeError> {
    let name = mapping
        .get(semantic)
        .ok_or_else(|| err("fixture_parameter_mapping", semantic))?;
    values
        .get(name)
        .ok_or_else(|| err("fixture_parameter_uniform", name))
}
fn expect_mapped(
    values: &BTreeMap<String, ConstantValue>,
    mapping: &BTreeMap<String, String>,
    semantic: &str,
    expected: ConstantValue,
) -> Result<(), SpikeError> {
    if mapped(values, mapping, semantic)? != &expected {
        return Err(err("fixture_parameter_disagreement", semantic));
    }
    Ok(())
}
fn validate_fixture_parameters(
    case: &FreezeCase,
    values: &BTreeMap<String, ConstantValue>,
) -> Result<(), SpikeError> {
    let map = &case.parameter_uniforms;
    let identity = vec![
        1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
    ];
    expect_mapped(values, map, "mvp", ConstantValue::Floats(identity))?;
    let required: Vec<&str> = match &case.oracle {
        FreezeOracle::Edge { params, .. } => {
            for (key, value) in [
                ("threshold", params.threshold),
                ("multiply", params.multiply),
                ("blend_alpha", params.blend_alpha),
            ] {
                expect_mapped(values, map, key, ConstantValue::Float(value))?;
            }
            expect_mapped(
                values,
                map,
                "background",
                ConstantValue::Floats(params.background.to_vec()),
            )?;
            expect_mapped(
                values,
                map,
                "edge",
                ConstantValue::Floats(params.edge.to_vec()),
            )?;
            let ConstantValue::Float(size) = mapped(values, map, "detection_size")? else {
                return Err(err("fixture_parameter_type", "detection_size"));
            };
            let ConstantValue::Floats(res) = mapped(values, map, "texture0_resolution")? else {
                return Err(err("fixture_parameter_type", "texture0_resolution"));
            };
            if res.len() != 4
                || res[0] != case.width as f32
                || res[1] != case.height as f32
                || res[2] != case.width as f32
                || res[3] != case.height as f32
                || params.texel_step != [(1.0 / res[2]) * size, (1.0 / res[3]) * size]
            {
                return Err(err(
                    "fixture_kernel_step",
                    "CPU step must equal actual vertex size/res.zw with source physical dimensions",
                ));
            }
            vec![
                "mvp",
                "threshold",
                "multiply",
                "blend_alpha",
                "background",
                "edge",
                "detection_size",
                "texture0_resolution",
            ]
        }
        FreezeOracle::Water { params } => {
            let resolution = params.vertex.texture1_resolution;
            if resolution[0] != 7.0 || resolution[1] != 5.0 {
                return Err(err(
                    "fixture_mask_extent",
                    "texture1_resolution.xy must match the uploaded physical mask extent 7x5",
                ));
            }
            for (key, value) in [
                ("time", params.shader.time),
                ("speed", params.shader.speed),
                ("scale", params.shader.scale),
                ("strength", params.shader.strength),
                ("perspective", params.shader.perspective),
                ("angle_radians", params.vertex.angle_radians),
            ] {
                expect_mapped(values, map, key, ConstantValue::Float(value))?;
            }
            expect_mapped(
                values,
                map,
                "texture1_resolution",
                ConstantValue::Floats(params.vertex.texture1_resolution.to_vec()),
            )?;
            vec![
                "mvp",
                "time",
                "speed",
                "scale",
                "strength",
                "perspective",
                "angle_radians",
                "texture1_resolution",
            ]
        }
    };
    if map.len() != required.len() || required.iter().any(|key| !map.contains_key(*key)) {
        return Err(err(
            "fixture_parameter_mapping",
            "exact admitted oracle parameter set required",
        ));
    }
    Ok(())
}

fn freeze(config_path: &Path, out: &Path) -> Result<bool, SpikeError> {
    use scene_shader_spike::oracle::{self, OracleFixture};
    let deadline = Instant::now() + Duration::from_secs(worker::JOB_SECONDS);
    let cancel = worker::Cancellation::install()?;
    let raw = read_json(config_path, None)?;
    let config: FreezeConfig =
        serde_json::from_value(raw.clone()).map_err(|e| err("freeze_config", e.to_string()))?;
    if config.cases.is_empty() || config.cases.len() > 128 || config.mutation_pairs.len() > 128 {
        return Err(err(
            "freeze_case_count",
            "1..128 cases and at most128 mutation pairs",
        ));
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(out)
        .map_err(|e| err("freeze_new_output", e.to_string()))?;
    let mut fixtures: BTreeMap<String, OracleFixture> = BTreeMap::new();
    let mut packets = Vec::new();
    for case in config.cases {
        if Instant::now() >= deadline || cancel.is_cancelled() {
            return Err(err(
                "fixture_job_deadline_or_cancelled",
                "before next fixture",
            ));
        }
        if case.label.len() > 128 || fixtures.contains_key(&case.label) {
            return Err(err("fixture_label", "bounded unique labels required"));
        }
        let response = read_json(&case.response, Some(&case.response_sha256))?;
        let response: CompileResponse =
            serde_json::from_value(response).map_err(|e| err("fixture_response", e.to_string()))?;
        let program = response
            .result
            .map_err(|e| err("fixture_compile_failure", e.to_string()))?;
        let pipeline = response
            .pipeline
            .ok_or_else(|| err("fixture_plan", "compiled response lacks pipeline"))?;
        let source = fixture_source(case.width, case.height, &case.source_pattern)?;
        let mut background = oracle::diagnostic_image(case.width, case.height)
            .map_err(|e| err("fixture_background", e.to_string()))?;
        for pixel in background.rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
            pixel[1] = 255 - pixel[1];
            pixel[3] = 255;
        }
        let (fixture, max_rgba_error, exact_raw_alpha) = match &case.oracle {
            FreezeOracle::Edge { params, profile } => {
                if case.texture_assignment != TextureAssignment::Original {
                    return Err(err(
                        "fixture_texture_assignment",
                        "edge has no mask slot to swap",
                    ));
                }
                (
                    oracle::edge_fixture(case.label.clone(), source, background, *params, *profile)
                        .map_err(|e| err("edge_fixture", e.to_string()))?,
                    1,
                    true,
                )
            }
            FreezeOracle::Water { params } => {
                if case.texture_assignment == TextureAssignment::SwapSourceMask
                    && !matches!(case.intent, FixtureIntent::Diagnostic)
                {
                    return Err(err(
                        "fixture_texture_assignment",
                        "slot swap is an explicit diagnostic mutation",
                    ));
                }
                let constructor = match case.texture_assignment {
                    TextureAssignment::Original => oracle::water_fixture,
                    TextureAssignment::SwapSourceMask => oracle::water_swapped_fixture,
                };
                (
                    constructor(
                        case.label.clone(),
                        source,
                        fixture_mask(&case.mask_pattern),
                        background,
                        *params,
                    )
                    .map_err(|e| err("water_fixture", e.to_string()))?,
                    WATER_HARDWARE_MAX_RGBA_ERROR,
                    false,
                )
            }
        };
        let mut uniform_bytes = BTreeMap::new();
        let mut assigned = std::collections::BTreeSet::new();
        let mut uploaded_values = BTreeMap::new();
        let mut uniform_audit = Vec::new();
        for block in &pipeline.uniform_blocks {
            let mut block = block.clone();
            for field in &mut block.fields {
                let original = field.value.clone();
                if let Some(value) = case.uniform_values.get(&field.name) {
                    if matches!(case.intent, FixtureIntent::Authored)
                        && original.as_ref().is_some_and(|v| v != value)
                    {
                        return Err(err("fixture_authored_value_changed", &field.name));
                    }
                    field.value = Some(value.clone());
                    assigned.insert(field.name.clone());
                }
                let value = field
                    .value
                    .as_ref()
                    .ok_or_else(|| err("fixture_missing_builtin", &field.name))?;
                if let Some(previous) = uploaded_values.insert(field.name.clone(), value.clone())
                    && &previous != value
                {
                    return Err(err("fixture_ambiguous_stage_value", &field.name));
                }
                uniform_audit.push(json!({"stage":block.stage,"binding":block.binding,"name":field.name,"material_identifier":field.material,"resolved_source_value":original,"uploaded_value":value,"explicit_test_override":case.uniform_values.contains_key(&field.name)}));
            }
            let bytes = scene_shader_spike::frontend::pack_uniform_block(&block, &BTreeMap::new())?;
            uniform_bytes.insert(block.binding, bytes);
        }
        for key in case.uniform_values.keys() {
            if !assigned.contains(key) {
                return Err(err("fixture_unbound_uniform", key));
            }
        }
        validate_fixture_parameters(&case, &uploaded_values)?;
        let mut attributes = Vec::new();
        for attr in &pipeline.attributes {
            let (components, offset) =
                if attr.name == case.position_attribute && attr.ty == ValueType::Vec3 {
                    (3, 0)
                } else if attr.name == case.tex_coord_attribute && attr.ty == ValueType::Vec2 {
                    (2, 12)
                } else {
                    return Err(err("fixture_attribute_mapping", &attr.name));
                };
            attributes.push(json!({"location":attr.location,"components":components,"scalar":"Float","offset":offset}));
        }
        if attributes.len() != 2 {
            return Err(err(
                "fixture_attribute_mapping",
                "position plus texcoord required",
            ));
        }
        let mut vertex_bytes = Vec::new();
        for vertex in &fixture.vertices {
            for value in vertex.position.iter().chain(vertex.tex_coord.iter()) {
                vertex_bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        let textures = match &fixture.mask {
            Some(mask) => BTreeMap::from([
                (0, json!([fixture.source, fixture.source_profile])),
                (1, json!([mask, fixture.mask_profile])),
            ]),
            None => BTreeMap::from([(0, json!([fixture.source, fixture.source_profile]))]),
        };
        let slots: Vec<_> = pipeline.samplers.iter().map(|s| s.slot).collect();
        if slots != textures.keys().copied().collect::<Vec<_>>() {
            return Err(err(
                "fixture_texture_slots",
                "test images must match exact declared sparse slots",
            ));
        }
        packets.push(json!({"label":case.label,"intent":case.intent,"texture_assignment":case.texture_assignment,"parameter_uniforms":case.parameter_uniforms,"uniform_audit":uniform_audit,"program_response":case.response,"program_response_sha256":case.response_sha256,"program_route":program.route,"normalized_source_sha256":pipeline.source_sha256,"closure":pipeline.closure,"input":{"width":case.width,"height":case.height,"vertex_bytes":vertex_bytes,"vertex_stride":20,"vertex_count":6,"attributes":attributes,"uniform_bytes":uniform_bytes,"textures":textures,"background":fixture.background},"fixture":fixture,"admission":{"max_rgba_error":max_rgba_error,"raw_alpha_exact_at_texel_center":exact_raw_alpha,"composite_alpha_same_bound":true},"coordinate_policy":"Identity MVP, top-left UVs; explicit test profile, not upstream projection default."}));
        fixtures.insert(case.label, fixture);
    }
    let mut witnesses = Vec::new();
    for pair in config.mutation_pairs {
        let reference = fixtures
            .get(&pair.reference)
            .ok_or_else(|| err("mutation_reference", &pair.reference))?;
        let mutation = fixtures
            .get(&pair.mutation)
            .ok_or_else(|| err("mutation_target", &pair.mutation))?;
        if (reference.raw_expected.width, reference.raw_expected.height)
            != (mutation.raw_expected.width, mutation.raw_expected.height)
        {
            return Err(err(
                "mutation_dimensions",
                "matching source/output dimensions required",
            ));
        }
        let max = reference
            .raw_expected
            .rgba
            .iter()
            .zip(&mutation.raw_expected.rgba)
            .enumerate()
            .filter(|(i, _)| i % 4 != 3)
            .map(|(_, (&a, &b))| a.abs_diff(b))
            .max()
            .unwrap_or(0);
        if max < 8 {
            return Err(err(
                "vacuous_mutation",
                format!(
                    "{}→{} maxRGBseparation{max}<8LSB",
                    pair.reference, pair.mutation
                ),
            ));
        }
        witnesses.push(json!({"reference":pair.reference,"mutation":pair.mutation,"max_rgb_separation":max,"minimum":8}));
    }
    let report = json!({"schema_version":1,"status":"CPU_FIXTURE_FROZEN","gpu_status":"NOT_RUN","profile_json_sha256":input::digest(&serde_json::to_vec(&raw).map_err(|e|err("config_json",e.to_string()))?),"fixtures":packets,"mutation_witnesses":witnesses,"coverage_note":"Freezing does not assert the full QA matrix is present. Independent review must admit the explicit profile before GPU GO."});
    // Count pretty serialization without retaining another full JSON allocation.
    struct ByteCount(usize);
    impl std::io::Write for ByteCount {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .ok_or_else(|| std::io::Error::other("JSON byte count overflow"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut pretty = ByteCount(0);
    serde_json::to_writer_pretty(&mut pretty, &report)
        .map_err(|e| err("fixture_manifest", e.to_string()))?;
    let bytes = serde_json::to_vec(&report).map_err(|e| err("fixture_manifest", e.to_string()))?;
    eprintln!(
        "fixture_json_bytes pretty={} compact={} cap={}",
        pretty.0,
        bytes.len(),
        worker::IPC_BYTES
    );
    let path = out.join("fixtures.json");
    worker::write_private(&path, &bytes)?;
    println!("{} sha256={}", path.display(), input::digest(&bytes));
    Ok(true)
}

#[cfg(test)]
mod fixture_policy_tests {
    use super::*;
    use scene_shader_spike::oracle::{
        Filter, SampleProfile, WaterFixtureParams, WaterParams, WaterVertexPolicy, Wrap,
    };

    fn water_case() -> (FreezeCase, BTreeMap<String, ConstantValue>) {
        let profile = SampleProfile {
            filter: Filter::Linear,
            wrap_u: Wrap::Clamp,
            wrap_v: Wrap::Clamp,
        };
        let params = WaterFixtureParams {
            shader: WaterParams {
                time: 0.375,
                speed: 2.,
                scale: 40.,
                strength: 0.1,
                perspective: 0.03,
            },
            vertex: WaterVertexPolicy {
                angle_radians: 0.6,
                base_y: 1.,
                texture1_resolution: [7., 5., 6., 4.],
            },
            source_profile: profile,
            mask_profile: profile,
        };
        let mut values: BTreeMap<String, ConstantValue> = BTreeMap::from([
            (
                "mvp".into(),
                ConstantValue::Floats(vec![
                    1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1.,
                ]),
            ),
            (
                "texture1_resolution".into(),
                ConstantValue::Floats(params.vertex.texture1_resolution.to_vec()),
            ),
        ]);
        for (key, value) in [
            ("time", params.shader.time),
            ("speed", params.shader.speed),
            ("scale", params.shader.scale),
            ("strength", params.shader.strength),
            ("perspective", params.shader.perspective),
            ("angle_radians", params.vertex.angle_radians),
        ] {
            values.insert(key.into(), ConstantValue::Float(value));
        }
        let case = FreezeCase {
            label: "original-test-profile".into(),
            response: PathBuf::from("unused"),
            response_sha256: String::new(),
            width: 17,
            height: 13,
            source_pattern: SourcePattern::Asymmetric,
            mask_pattern: MaskPattern::Spatial,
            position_attribute: "position".into(),
            tex_coord_attribute: "uv".into(),
            intent: FixtureIntent::Diagnostic,
            parameter_uniforms: values
                .keys()
                .map(|key| (key.clone(), key.clone()))
                .collect(),
            uniform_values: BTreeMap::new(),
            texture_assignment: TextureAssignment::Original,
            oracle: FreezeOracle::Water { params },
        };
        (case, values)
    }

    #[test]
    fn nonidentity_mask_scale_is_admitted_only_with_matching_physical_extent() {
        let (mut case, mut values) = water_case();
        validate_fixture_parameters(&case, &values).unwrap();
        let FreezeOracle::Water { params } = &mut case.oracle else {
            unreachable!()
        };
        params.vertex.texture1_resolution = [8., 8., 7., 5.];
        values.insert(
            "texture1_resolution".into(),
            ConstantValue::Floats(vec![8., 8., 7., 5.]),
        );
        assert_eq!(
            validate_fixture_parameters(&case, &values)
                .unwrap_err()
                .feature,
            "fixture_mask_extent"
        );
    }

    #[test]
    fn independent_oracle_and_uploaded_uniform_disagreement_is_rejected() {
        let (case, mut values) = water_case();
        values.insert("perspective".into(), ConstantValue::Float(1.));
        assert_eq!(
            validate_fixture_parameters(&case, &values)
                .unwrap_err()
                .feature,
            "fixture_parameter_disagreement"
        );
    }
}
