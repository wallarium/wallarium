//! This binary runs one test so its 1 MiB soft and hard `RLIMIT_FSIZE` is inherited only by the worker.
#![cfg(target_os = "linux")]

#[path = "support/shader_fixture.rs"]
mod shader_fixture;

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use rustix::process::{self, Resource, Rlimit};
use shader_fixture::fixture_source;
use wlr_content::shader::{
    model::{CompileRequest, CompileResponse, CompilerRoute},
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
        .transact(
            &CompileRequest::Prepare(fixture_source()),
            deadline,
            &|| false,
        )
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
