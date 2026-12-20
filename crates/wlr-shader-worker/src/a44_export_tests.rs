//! Ignored CPU-only response exporter. Original fixture JSON is never rewritten.

use super::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use wlr_content::shader::model::{
    CompiledProgram, CompilerRoute, PipelineInput, SamplerPolicy, SamplingAddress, SamplingFilter,
    SamplingFormat,
};

const ORIGINAL_SHA: &str = "7f90176871ed53ee855da9c30ef46197dcf7c56fe644f704510b25c30b871766";

#[derive(Deserialize)]
struct Packet {
    fixtures: Vec<Case>,
}
#[derive(Deserialize)]
struct Case {
    program_response: PathBuf,
    program_response_sha256: String,
    input: Input,
    fixture: Fixture,
}
#[derive(Deserialize)]
struct Input {
    textures: BTreeMap<u32, (Image, Profile)>,
}
#[derive(Deserialize)]
struct Fixture {
    source_profile: Profile,
    mask_profile: Option<Profile>,
    source: Image,
    mask: Option<Image>,
    mip_count: u32,
    lod: f64,
}
#[derive(Deserialize, PartialEq, Eq)]
struct Image {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}
#[derive(Deserialize, PartialEq, Eq)]
struct Profile {
    filter: String,
    wrap_u: String,
    wrap_v: String,
}
#[derive(Deserialize)]
struct OriginalResponse {
    pipeline: PipelineInput,
    result: Result<CompiledProgram, SpikeError>,
}
#[derive(Serialize)]
struct LegacyResponse<'a> {
    pipeline: &'a PipelineInput,
    result: Result<&'a CompiledProgram, ()>,
    peak_rss_kib: Option<u64>,
}

// Timing is measured per independent compile, but is not semantic program identity.
// Preserve it in provenance rather than the evaluator's legacy response digest.
fn deterministic_response(
    pipeline: &PipelineInput,
    program: &mut CompiledProgram,
) -> (Vec<u8>, u64) {
    let measured_elapsed_micros = program.elapsed_micros;
    program.elapsed_micros = 0;
    let response = LegacyResponse {
        pipeline,
        result: Ok(program),
        peak_rss_kib: None,
    };
    (
        serde_json::to_vec(&response).expect("legacy probe response"),
        measured_elapsed_micros,
    )
}

fn env_path(name: &str) -> PathBuf {
    let value = std::env::var_os(name).unwrap_or_else(|| panic!("{name} required"));
    assert!(value.len() <= 4096, "bounded environment path required");
    let path = PathBuf::from(value);
    assert!(path.is_absolute(), "{name} must be absolute");
    path
}

fn read_pinned(path: &Path, expected: &str) -> Vec<u8> {
    assert_eq!(expected.len(), 64, "SHA256 required");
    assert!(path.is_absolute() && path.as_os_str().len() <= 4096);
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .expect("open pinned regular input");
    let mut file = File::from(fd);
    let metadata = file.metadata().expect("input metadata");
    assert!(metadata.is_file() && metadata.len() <= IPC_FRAME_BYTES as u64);
    let mut bytes = Vec::new();
    (&mut file)
        .take(IPC_FRAME_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .expect("bounded input read");
    assert!(bytes.len() <= IPC_FRAME_BYTES);
    assert_eq!(
        crate::sha256_hex(&bytes),
        expected,
        "pinned input SHA mismatch"
    );
    bytes
}

fn write_private(path: &Path, bytes: &[u8], output_bytes: &mut usize) -> String {
    *output_bytes = output_bytes
        .checked_add(bytes.len())
        .expect("output accounting");
    assert!(*output_bytes <= 64 << 20, "64MiB aggregate evidence cap");
    assert!(bytes.len() <= IPC_FRAME_BYTES, "bounded evidence output");
    create_file(
        path.parent().expect("output parent"),
        path.file_name()
            .expect("output name")
            .to_str()
            .expect("fixed UTF8 output name"),
    )
    .expect("create_new0600 evidence")
    .write_all(bytes)
    .expect("write evidence");
    crate::sha256_hex(bytes)
}

fn address(value: &str) -> SamplingAddress {
    match value {
        "Clamp" => SamplingAddress::ClampToEdge,
        "Repeat" => SamplingAddress::Repeat,
        _ => panic!("unsupported frozen address profile"),
    }
}

fn policies(case: &Case, pipeline: &PipelineInput) -> Vec<SamplerPolicy> {
    assert_eq!(case.fixture.mip_count, 1);
    assert_eq!(case.fixture.lod, 0.0);
    assert!(pipeline.samplers.len() <= 8);
    assert_eq!(pipeline.samplers.len(), case.input.textures.len());
    pipeline
        .samplers
        .iter()
        .map(|sampler| {
            let (image, profile) = case
                .input
                .textures
                .get(&sampler.slot)
                .expect("exact sampler texture slot");
            assert!(
                image.width > 0 && image.height > 0 && image.width <= 4096 && image.height <= 4096
            );
            assert_eq!(
                image.rgba.len() as u64,
                u64::from(image.width) * u64::from(image.height) * 4
            );
            let (authored, authored_image) = match (sampler.slot, sampler.asset.as_ref()) {
                (0, None) => (&case.fixture.source_profile, &case.fixture.source),
                (1, Some(_)) => (
                    case.fixture
                        .mask_profile
                        .as_ref()
                        .expect("named mask profile"),
                    case.fixture.mask.as_ref().expect("named mask image"),
                ),
                _ => panic!("outside pinned production CurrentImage/named-mask profile"),
            };
            assert!(profile == authored, "input and fixture profiles must agree");
            assert!(
                image == authored_image,
                "input and fixture texture bytes/extents must agree"
            );
            assert_eq!(profile.filter, "Linear");
            SamplerPolicy {
                slot: sampler.slot,
                texture_binding: sampler.texture_binding,
                sampler_binding: sampler.sampler_binding,
                stages: sampler.stages.clone(),
                storage: [image.width, image.height],
                mip_count: 1,
                mag: SamplingFilter::Linear,
                min: SamplingFilter::Linear,
                mip: SamplingFilter::Linear,
                address_u: address(&profile.wrap_u),
                address_v: address(&profile.wrap_v),
                format: SamplingFormat::Rgba8Unorm,
            }
        })
        .collect()
}

#[test]
#[ignore = "ENV-only CPU export: requires pinned original44, trusted worker and new private output directory"]
fn export_original44_production_responses() {
    let input = env_path("WLR_A44_INPUT");
    let expected = std::env::var("WLR_A44_INPUT_SHA256").expect("WLR_A44_INPUT_SHA256 required");
    assert_eq!(expected, ORIGINAL_SHA, "only original frozen44 admitted");
    let bytes = read_pinned(&input, &expected);
    let packet: Packet = serde_json::from_slice(&bytes).expect("typed frozen envelope");
    assert_eq!(packet.fixtures.len(), 44);
    let worker = env_path("WLR_A44_WORKER");
    let out = env_path("WLR_A44_OUTPUT_DIR");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&out)
        .expect("new private output leaf required");
    let mut output_bytes = 0;
    let mut source_responses = BTreeMap::new();
    let mut variants: BTreeMap<String, (PathBuf, String)> = BTreeMap::new();
    let mut mappings = Vec::new();
    let mut provenance = Vec::new();
    for (index, case) in packet.fixtures.iter().enumerate() {
        // Verify every referenced file, even when its semantic program is cached.
        let response_bytes = read_pinned(&case.program_response, &case.program_response_sha256);
        source_responses.insert(case.program_response_sha256.clone(), ());
        let response: OriginalResponse =
            serde_json::from_slice(&response_bytes).expect("typed original response");
        assert_eq!(
            response.result.expect("original compile success").route,
            CompilerRoute::NagaGlsl
        );
        let policies = policies(case, &response.pipeline);
        let request = CompileRequest::Compile {
            pipeline: response.pipeline,
            policies,
        };
        let request_bytes = serde_json::to_vec(&request).expect("request identity");
        assert!(request_bytes.len() <= IPC_FRAME_BYTES);
        let key = crate::sha256_hex(&request_bytes);
        if !variants.contains_key(&key) {
            let deadline = Instant::now() + Duration::from_secs(PROGRAM_SECONDS);
            let result = transact(&worker, &request, deadline, &|| false)
                .expect("owned compile transaction");
            let CompileResponse::Compiled(result) = result else {
                panic!("strict compile response: phase mismatch")
            };
            let mut program = result.expect("strict compile response");
            assert_eq!(program.route, CompilerRoute::NagaGlsl);
            let CompileRequest::Compile { pipeline, policies } = &request else {
                unreachable!()
            };
            let (response_bytes, measured_elapsed_micros) =
                deterministic_response(pipeline, &mut program);
            let target = out.join(format!("response-{:03}.json", variants.len()));
            let sha = write_private(&target, &response_bytes, &mut output_bytes);
            provenance.push(serde_json::json!({"measured_elapsed_micros":measured_elapsed_micros,"legacy_elapsed_micros":0,"request_sha256":key,"original_response_sha256":case.program_response_sha256,"policies":policies,"derived_response":target,"derived_sha256":sha}));
            variants.insert(key.clone(), (target, sha));
        }
        let (target, sha) = &variants[&key];
        mappings.push(serde_json::json!({"fixture_index":index,"original_response_sha256":case.program_response_sha256,"program_response":target,"program_response_sha256":sha}));
    }
    assert_eq!(
        source_responses.len(),
        4,
        "exact pinned four-response packet"
    );
    write_private(
        &out.join("mapping.json"),
        &serde_json::to_vec(&mappings).expect("mapping JSON"),
        &mut output_bytes,
    );
    write_private(&out.join("provenance.json"), &serde_json::to_vec(&serde_json::json!({"original44_sha256":ORIGINAL_SHA,"cases":44,"distinct_compiles":variants.len(),"responses":provenance,"fixture_transport":"ENV replaces only response path/hash; original44 is never reserialized here"})).expect("provenance JSON"), &mut output_bytes);
}

#[test]
fn frozen_profiles_map_current_image_and_named_mask_addresses() {
    let case: Case = serde_json::from_value(serde_json::json!({
        "program_response":"/unused", "program_response_sha256":"unused",
        "input":{"textures":{
            "0":[{"width":1,"height":1,"rgba":[1,2,3,255]}, {"filter":"Linear","wrap_u":"Repeat","wrap_v":"Clamp"}],
            "1":[{"width":1,"height":1,"rgba":[4,5,6,255]}, {"filter":"Linear","wrap_u":"Clamp","wrap_v":"Repeat"}]
        }},
        "fixture":{
            "source":{"width":1,"height":1,"rgba":[1,2,3,255]},
            "mask":{"width":1,"height":1,"rgba":[4,5,6,255]},
            "source_profile":{"filter":"Linear","wrap_u":"Repeat","wrap_v":"Clamp"},
            "mask_profile":{"filter":"Linear","wrap_u":"Clamp","wrap_v":"Repeat"},
            "mip_count":1,"lod":0
        }
    })).expect("first-party profile control");
    let mut pipeline: PipelineInput = serde_json::from_value(serde_json::json!({
        "label":"first-party", "vertex":"", "fragment":"", "attributes":[], "varyings":[],
        "uniform_blocks":[], "samplers":[], "closure":[], "combos":{}, "discovered_combos":{}, "source_sha256":""
    })).expect("first-party pipeline");
    pipeline.samplers = vec![
        wlr_content::shader::model::SamplerBinding {
            slot: 0,
            texture_binding: 2,
            sampler_binding: 3,
            stages: vec![wlr_content::shader::model::Stage::Fragment],
            asset: None,
        },
        wlr_content::shader::model::SamplerBinding {
            slot: 1,
            texture_binding: 4,
            sampler_binding: 5,
            stages: vec![wlr_content::shader::model::Stage::Fragment],
            asset: Some("first-party-mask".into()),
        },
    ];
    let resolved = policies(&case, &pipeline);
    assert_eq!(resolved[0].address_u, SamplingAddress::Repeat);
    assert_eq!(resolved[0].address_v, SamplingAddress::ClampToEdge);
    assert_eq!(resolved[1].address_u, SamplingAddress::ClampToEdge);
    assert_eq!(resolved[1].address_v, SamplingAddress::Repeat);
}

#[test]
fn diagnostic_timing_is_not_semantic_response_identity() {
    let mut pipeline: PipelineInput = serde_json::from_value(serde_json::json!({
        "label":"first-party", "vertex":"", "fragment":"", "attributes":[], "varyings":[],
        "uniform_blocks":[], "samplers":[], "closure":[], "combos":{}, "discovered_combos":{}, "source_sha256":""
    })).expect("pipeline control");
    let mut program: CompiledProgram = serde_json::from_value(serde_json::json!({
        "route":"NagaGlsl", "elapsed_micros":3358,
        "vertex":{"stage":"Vertex","wgsl":"vertex control","entry_point":"main","bindings":[],"inputs":[],"outputs":[]},
        "fragment":{"stage":"Fragment","wgsl":"fragment control","entry_point":"main","bindings":[],"inputs":[],"outputs":[]}
    })).expect("program control");
    let (first, measured) = deterministic_response(&pipeline, &mut program);
    assert_eq!(measured, 3358);
    assert_eq!(program.elapsed_micros, 0);
    program.elapsed_micros = 3470;
    let (second, measured) = deterministic_response(&pipeline, &mut program);
    assert_eq!(measured, 3470);
    assert_eq!(crate::sha256_hex(&first), crate::sha256_hex(&second));
    program.fragment.wgsl.push_str(" changed");
    assert_ne!(first, deterministic_response(&pipeline, &mut program).0);
    program.fragment.wgsl = "fragment control".into();
    program.fragment.entry_point = "other".into();
    assert_ne!(first, deterministic_response(&pipeline, &mut program).0);
    program.fragment.entry_point = "main".into();
    program
        .fragment
        .bindings
        .push(wlr_content::shader::model::ReflectedBinding {
            group: 0,
            binding: 2,
            name: "resource".into(),
            kind: "texture".into(),
            min_size: None,
            active: true,
            members: Vec::new(),
        });
    assert_ne!(first, deterministic_response(&pipeline, &mut program).0);
    program.fragment.bindings.clear();
    pipeline.source_sha256 = "different-source".into();
    assert_ne!(first, deterministic_response(&pipeline, &mut program).0);
    // Policy identity belongs to the independent compile request. It must not be
    // aliased merely because two requests happen to generate identical programs.
    let mut policy = SamplerPolicy {
        slot: 0,
        texture_binding: 2,
        sampler_binding: 3,
        stages: vec![wlr_content::shader::model::Stage::Fragment],
        storage: [7, 5],
        mip_count: 1,
        mag: SamplingFilter::Linear,
        min: SamplingFilter::Linear,
        mip: SamplingFilter::Linear,
        address_u: SamplingAddress::ClampToEdge,
        address_v: SamplingAddress::ClampToEdge,
        format: SamplingFormat::Rgba8Unorm,
    };
    let request_before = serde_json::to_vec(&(&pipeline, &policy)).expect("request identity");
    policy.storage = [17, 13];
    let request_after =
        serde_json::to_vec(&(&pipeline, &policy)).expect("changed request identity");
    assert_ne!(
        crate::sha256_hex(&request_before),
        crate::sha256_hex(&request_after)
    );
}
