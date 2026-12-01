//! Run the ignored test under prlimit so libtest inherits its limits.
//! The cap arithmetic itself is tested in `wlr_process::limits`.
use super::*;
use wlr_content::shader::model::CompilerRoute;

#[test]
#[ignore = "ENV-only: exact worker procfd/SHA and inherited soft+hard FSIZE1MiB required"]
fn real_worker_prepares_and_compiles_under_inherited_one_mib_file_cap() {
    let inherited = rustix::process::getrlimit(rustix::process::Resource::Fsize);
    assert_eq!(
        inherited.current,
        Some(1 << 20),
        "ENV must apply inherited soft FSIZE1MiB"
    );
    assert_eq!(
        inherited.maximum,
        Some(1 << 20),
        "ENV must apply inherited hard FSIZE1MiB"
    );
    let executable =
        std::env::var("WLR_SHADER_LIMIT_WORKER").expect("explicit trusted procfd worker required");
    let expected =
        std::env::var("WLR_SHADER_LIMIT_WORKER_SHA256").expect("explicit worker SHA required");
    let parts: Vec<_> = executable.split('/').collect();
    assert!(
        executable.len() <= 4096
            && parts.len() == 5
            && parts[0].is_empty()
            && parts[1] == "proc"
            && parts[3] == "fd"
            && parts[2].parse::<u32>().is_ok_and(|pid| pid > 0)
            && parts[4].parse::<u32>().is_ok(),
        "exact caller-held procfd capability required"
    );
    assert!(expected.len() == 64 && expected.bytes().all(|c| c.is_ascii_hexdigit()));
    // The caller retains the execution authority. This read pin verifies the
    // exact capability without canonicalizing/recovering its original filename.
    let fd = rustix::fs::open(
        Path::new(&executable),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .expect("open exact procfd read pin");
    let mut pin = File::from(fd);
    let before = pin.metadata().expect("worker metadata");
    assert!(
        before.is_file()
            && before.len() <= 512 << 20
            && (before.uid() == 0 || before.uid() == rustix::process::getuid().as_raw())
            && before.mode() & 0o111 != 0
            && before.mode() & 0o6022 == 0
    );
    let mut bytes = Vec::new();
    (&mut pin)
        .take((512 << 20) + 1)
        .read_to_end(&mut bytes)
        .expect("bounded worker read");
    assert!(bytes.len() <= 512 << 20 && bytes.starts_with(b"\x7fELF"));
    assert_eq!(crate::sha256_hex(&bytes), expected);
    drop(bytes);
    let source = super::tests::fixture_source();
    let end = Instant::now() + Duration::from_secs(30);
    let response = transact(
        Path::new(&executable),
        &CompileRequest::Prepare(source),
        end,
        &|| false,
    )
    .expect("real prepare child must honor inherited hard cap");
    let CompileResponse::Prepared(Ok(pipeline)) = response else {
        panic!("prepare phase must succeed")
    };
    assert!(pipeline.samplers.is_empty());
    let request = CompileRequest::Compile {
        pipeline,
        policies: Vec::new(),
    };
    let response = transact(Path::new(&executable), &request, end, &|| false)
        .expect("real compile child must honor inherited hard cap");
    let CompileResponse::Compiled(Ok(program)) = response else {
        panic!("compile phase must succeed")
    };
    let CompileRequest::Compile { pipeline, .. } = request else {
        unreachable!("locally constructed compile request")
    };
    assert_eq!(program.route, CompilerRoute::NagaGlsl);
    assert!(
        !pipeline.vertex.is_empty()
            && !program.vertex.wgsl.is_empty()
            && !program.fragment.wgsl.is_empty()
    );
    let after = pin.metadata().expect("held worker metadata after");
    let binding = std::fs::metadata(&executable).expect("caller procfd must remain bound");
    for actual in [after, binding] {
        assert_eq!(
            (
                actual.dev(),
                actual.ino(),
                actual.len(),
                actual.mode(),
                actual.mtime_nsec(),
                actual.mtime(),
                actual.ctime_nsec(),
                actual.ctime()
            ),
            (
                before.dev(),
                before.ino(),
                before.len(),
                before.mode(),
                before.mtime_nsec(),
                before.mtime(),
                before.ctime_nsec(),
                before.ctime()
            )
        );
    }
    // Both phase calls returned only after the existing owned retirement path;
    // this control asserts real protocol success, never independent descendants.
}
