//! This binary runs one test so its 1 MiB soft and hard `RLIMIT_FSIZE` is inherited only by the worker.
#![cfg(target_os = "linux")]

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use rustix::process::{self, Resource, Rlimit};
use wlr_content::shader::{
    model::{CompileRequest, CompileResponse, CompilerRoute, SourceProgram},
    worker::ShaderCompileHost,
};
use wlr_shader_worker::ShaderWorkerLauncher;

#[test]
#[ignore = "WLR_SHADER_WORKER"]
fn real_worker_prepares_and_compiles_under_inherited_one_mib_file_cap() {
    const FILE_CAP: u64 = 1 << 20;
    process::setrlimit(
        Resource::Fsize,
        Rlimit {
            current: Some(FILE_CAP),
            maximum: Some(FILE_CAP),
        },
    )
    .expect("set the test process file size cap");
    let inherited = process::getrlimit(Resource::Fsize);
    assert_eq!(inherited.current, Some(FILE_CAP));
    assert_eq!(inherited.maximum, Some(FILE_CAP));

    let path = PathBuf::from(std::env::var_os("WLR_SHADER_WORKER").expect("WLR_SHADER_WORKER"));
    let launcher = ShaderWorkerLauncher::new(&path);
    let deadline = Instant::now() + Duration::from_secs(30);
    let response = launcher
        .transact(&CompileRequest::Prepare(source()), deadline, &|| false)
        .expect("worker handles prepare under the inherited file size cap");
    let CompileResponse::Prepared(Ok(pipeline)) = response else {
        panic!("prepare must succeed: {response:?}");
    };
    assert!(pipeline.samplers.is_empty());
    assert!(!pipeline.vertex.is_empty());

    let request = CompileRequest::Compile {
        pipeline,
        policies: Vec::new(),
    };
    let response = launcher
        .transact(&request, deadline, &|| false)
        .expect("worker handles compile under the inherited file size cap");
    let CompileResponse::Compiled(Ok(program)) = response else {
        panic!("compile must succeed: {response:?}");
    };
    assert_eq!(program.route, CompilerRoute::NagaGlsl);
    assert!(!program.vertex.wgsl.is_empty());
    assert!(!program.fragment.wgsl.is_empty());
    assert!(launcher.retire(deadline).is_ok(), "worker must retire");
}

fn source() -> SourceProgram {
    SourceProgram {
        label: "first-party CPU control".into(),
        vertex: "attribute vec3 a_Position; attribute vec2 a_TexCoord; varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}".into(),
        fragment: "varying vec2 uv;void main(){gl_FragColor=vec4(uv,0.5,1.0);}".into(),
        material_constants: Default::default(),
        override_constants: Default::default(),
        material_combos: Default::default(),
        override_combos: Default::default(),
        material_textures: Default::default(),
        override_textures: Default::default(),
        closure: Vec::new(),
        scripted_constants: Default::default(),
    }
}
