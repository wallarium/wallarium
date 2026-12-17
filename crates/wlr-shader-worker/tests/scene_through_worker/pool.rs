use super::*;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::PathBuf,
    sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use rustix::{
    io::Errno,
    process::{Pid, Signal, kill_process, test_kill_process},
};
use wlr_content::shader::{
    model::{CompileRequest, CompileResponse, SourceProgram},
    worker::{ShaderCompileHost, ShaderHostError, serve},
};

const DEADLINE: &str = "worker: program_timeout: host/program deadline";
const CANCELLED: &str = "worker: cancelled: host requested stop";
static NEXT: AtomicUsize = AtomicUsize::new(0);

enum Startup<'a> {
    Serve,
    Hold,
    OversizedFrame,
    InjectFrame {
        request: &'a CompileRequest,
        response: &'a CompileResponse,
        extra: bool,
    },
}

/// Logs each launch before replacing the shell with the real worker. Tests
/// can hold workers before exec to make peak concurrency deterministic.
struct RecordedWorker {
    dir: PathBuf,
    executable: PathBuf,
}

impl RecordedWorker {
    fn new(startup: Startup<'_>) -> Self {
        fn quote(path: &Path) -> String {
            format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"))
        }

        let dir = std::env::temp_dir().join(format!(
            "wlr-worker-pool-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let executable = dir.join("worker");
        let fixture = Self { dir, executable };

        let real = quote(worker().executable());
        let startup = match startup {
            Startup::Serve => format!("exec {real} \"$@\""),
            Startup::Hold => format!(
                "while [ ! -e {} ]; do /bin/sleep 0.01; done\nexec {real} \"$@\"",
                quote(&fixture.dir.join("start"))
            ),
            Startup::OversizedFrame => format!(
                "/bin/dd bs=4 count=1 of=/dev/null 2>/dev/null\n\
                 printf '\\001\\000\\200\\000' | {real} \"$@\""
            ),
            Startup::InjectFrame {
                request,
                response,
                extra,
            } => {
                let payload = serde_json::to_vec(response).unwrap();
                let write_frame = |name, id: u64| {
                    let path = fixture.dir.join(name);
                    let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
                    frame.extend(id.to_le_bytes());
                    frame.extend_from_slice(&payload);
                    fs::write(&path, frame).unwrap();
                    quote(&path)
                };
                let used = quote(&fixture.dir.join("used"));
                let injected = write_frame("injected", 2);
                let request_size = 12 + serde_json::to_vec(request).unwrap().len();
                let first = if extra {
                    let valid = write_frame("valid", 1);
                    let start = quote(&fixture.dir.join("start"));
                    format!("/bin/cat {valid}\nwhile [ ! -e {start} ]; do /bin/sleep 0.01; done")
                } else {
                    String::new()
                };
                let sent = quote(&fixture.dir.join("sent"));
                format!(
                    "if [ -e {used} ]; then exec {real} \"$@\"; fi\n\
                     : > {used}\n\
                     /bin/dd bs=1 count={request_size} of=/dev/null 2>/dev/null\n\
                     {first}\n\
                     /bin/cat {injected}\n\
                     : > {sent}\n\
                     exec /bin/sleep 30"
                )
            }
        };
        let pids = quote(&fixture.dir.join("pids"));
        fs::write(
            &fixture.executable,
            format!("#!/bin/sh\nprintf '%s\\n' \"$$\" >> {pids}\n{startup}\n"),
        )
        .unwrap();
        fs::set_permissions(&fixture.executable, fs::Permissions::from_mode(0o700)).unwrap();
        fixture
    }

    /// Recycling by age is tested on its own
    /// (`an_aged_worker_recycles_before_its_next_request`); everywhere else a
    /// lifetime longer than any test run keeps it out of the process counts,
    /// however slowly a loaded machine serves the requests.
    fn launcher(&self) -> ShaderWorkerLauncher<'_> {
        self.launcher_with_lifetime(Duration::from_secs(24 * 60 * 60))
    }

    fn launcher_with_lifetime(&self, lifetime: Duration) -> ShaderWorkerLauncher<'_> {
        ShaderWorkerLauncher::with_worker_lifetime(&self.executable, lifetime)
    }

    fn pids(&self) -> Vec<Pid> {
        let pids = match fs::read_to_string(self.dir.join("pids")) {
            Ok(pids) => pids,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => panic!("read recorded worker PIDs: {error}"),
        };
        pids.lines()
            .map(|line| Pid::from_raw(line.parse().unwrap()).unwrap())
            .collect()
    }

    fn release(&self) {
        fs::write(self.dir.join("start"), "").unwrap();
    }
}

impl Drop for RecordedWorker {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn source(label: &str) -> SourceProgram {
    SourceProgram {
        label: label.into(),
        vertex: "attribute vec3 a_Position; void main(){gl_Position=vec4(a_Position,1.0);}".into(),
        fragment: "void main(){gl_FragColor=vec4(0.5,0.4,0.3,1.0);}".into(),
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

fn rejected_source() -> SourceProgram {
    let mut rejected = source("unsupported capability");
    rejected.fragment = "#require UnknownCapability\n".into();
    rejected
}

fn transact(launcher: &ShaderWorkerLauncher<'_>, request: &CompileRequest) -> CompileResponse {
    launcher
        .transact(request, Instant::now() + Duration::from_secs(10), &|| false)
        .expect("worker returned a response")
}

fn assert_reaped(pids: &[Pid]) {
    for &pid in pids {
        assert_eq!(test_kill_process(pid), Err(Errno::SRCH), "worker {pid}");
    }
}

#[test]
fn sequential_requests_reuse_one_process_and_match_fresh_responses() {
    let recorded = RecordedWorker::new(Startup::Serve);
    let launcher = recorded.launcher();
    let prepare = CompileRequest::Prepare(source("normal prepare"));
    let reject = CompileRequest::Prepare(rejected_source());
    let CompileResponse::Prepared(Ok(mut pipeline)) = transact(&worker(), &prepare) else {
        panic!("valid fixture must prepare");
    };
    assert!(matches!(
        transact(&worker(), &reject),
        CompileResponse::Prepared(Err(_))
    ));

    let compile = CompileRequest::Compile {
        pipeline: pipeline.clone(),
        policies: Vec::new(),
    };
    let (CompileResponse::Compiled(Ok(mut fresh)), CompileResponse::Compiled(Ok(mut pooled))) =
        (transact(&worker(), &compile), transact(&launcher, &compile))
    else {
        panic!("valid fixture must compile");
    };
    // Successful compilation includes the duration measured by that process.
    fresh.elapsed_micros = 0;
    pooled.elapsed_micros = 0;
    assert_eq!(
        serde_json::to_vec(&fresh).unwrap(),
        serde_json::to_vec(&pooled).unwrap()
    );

    pipeline.vertex = "#version 450\nvoid main() { invalid_glsl }".into();
    let reject_compile = CompileRequest::Compile {
        pipeline,
        policies: Vec::new(),
    };
    assert!(matches!(
        transact(&worker(), &reject_compile),
        CompileResponse::Compiled(Err(_))
    ));
    for request in [&prepare, &reject, &reject_compile]
        .into_iter()
        .cycle()
        .take(12)
    {
        let fresh = transact(&worker(), request);
        let pooled = transact(&launcher, request);
        assert_eq!(
            serde_json::to_vec(&fresh).unwrap(),
            serde_json::to_vec(&pooled).unwrap()
        );
    }
    let pids = recorded.pids();
    assert_eq!(pids.len(), 1);
    test_kill_process(pids[0]).expect("worker stays idle after the requests");
    drop(launcher);
    assert_reaped(&pids);
}

#[test]
fn worker_recycles_before_the_257th_request() {
    let recorded = RecordedWorker::new(Startup::Serve);
    let launcher = recorded.launcher();
    let request = CompileRequest::Prepare(rejected_source());
    for _ in 0..256 {
        assert!(matches!(
            transact(&launcher, &request),
            CompileResponse::Prepared(Err(_))
        ));
    }
    let first = recorded.pids();
    assert_eq!(first.len(), 1);
    assert!(matches!(
        transact(&launcher, &request),
        CompileResponse::Prepared(Err(_))
    ));
    assert_eq!(recorded.pids().len(), 2);
    assert_reaped(&first);
}

#[test]
fn an_aged_worker_recycles_before_its_next_request() {
    let recorded = RecordedWorker::new(Startup::Serve);
    let launcher = recorded.launcher_with_lifetime(Duration::ZERO);
    let request = CompileRequest::Prepare(rejected_source());
    assert!(matches!(
        transact(&launcher, &request),
        CompileResponse::Prepared(Err(_))
    ));
    let first = recorded.pids();
    assert_eq!(first.len(), 1);
    assert!(matches!(
        transact(&launcher, &request),
        CompileResponse::Prepared(Err(_))
    ));
    assert_eq!(recorded.pids().len(), 2);
    assert_reaped(&first);
}

#[test]
fn deadline_and_cancellation_reap_the_worker_and_the_next_request_succeeds() {
    let recorded = RecordedWorker::new(Startup::Serve);
    let launcher = recorded.launcher();
    let request = CompileRequest::Prepare(source("interruptible worker"));
    let expected = serde_json::to_vec(&transact(&launcher, &request)).unwrap();

    for (interrupt, failure) in [(false, DEADLINE), (true, CANCELLED)] {
        let before = recorded.pids();
        let pid = *before.last().unwrap();
        kill_process(pid, Signal::STOP).unwrap();
        let start = Instant::now();
        let deadline = start + Duration::from_millis(if interrupt { 3_000 } else { 100 });
        let error = launcher.transact(&request, deadline, &|| {
            interrupt && start.elapsed() >= Duration::from_millis(100)
        });
        assert!(matches!(error, Err(ShaderHostError::Failed(reason)) if reason == failure));
        assert_reaped(&[pid]);
        assert_eq!(
            recorded.pids(),
            before,
            "interrupt must not trigger a retry"
        );

        let response = transact(&launcher, &request);
        assert_eq!(serde_json::to_vec(&response).unwrap(), expected);
        assert_eq!(recorded.pids().len(), before.len() + 1);
    }
}

#[test]
fn an_idle_worker_killed_between_requests_is_replaced() {
    let recorded = RecordedWorker::new(Startup::Serve);
    let launcher = recorded.launcher();
    let request = CompileRequest::Prepare(source("worker recovery"));
    let before = transact(&launcher, &request);
    let first = recorded.pids();
    assert_eq!(first.len(), 1);
    kill_process(first[0], Signal::KILL).unwrap();

    let after = transact(&launcher, &request);
    assert_eq!(
        serde_json::to_vec(&before).unwrap(),
        serde_json::to_vec(&after).unwrap()
    );
    assert_eq!(recorded.pids().len(), 2);
    assert_reaped(&first);
}

#[test]
fn crash_on_a_fresh_worker_fails_like_a_one_shot_child() {
    let recorded = RecordedWorker::new(Startup::OversizedFrame);
    let launcher = recorded.launcher();
    let error = launcher.transact(
        &CompileRequest::Prepare(source("worker crash")),
        Instant::now() + Duration::from_secs(10),
        &|| false,
    );
    assert!(
        matches!(error, Err(ShaderHostError::Failed(reason)) if reason == "shader worker exited exit status: 1")
    );
    let pids = recorded.pids();
    // A fresh worker is the old one-shot child: its failure is final.
    assert_eq!(pids.len(), 1, "a fresh worker is not retried");
    assert_reaped(&pids);
}

#[test]
fn an_extra_response_is_discarded_and_the_next_request_uses_a_fresh_worker() {
    let first = source("first request");
    let expected = serve(CompileRequest::Prepare(first.clone()));
    let first = CompileRequest::Prepare(first);
    assert!(matches!(&expected, CompileResponse::Prepared(Ok(_))));
    let recorded = RecordedWorker::new(Startup::InjectFrame {
        request: &first,
        response: &expected,
        extra: true,
    });
    let launcher = recorded.launcher();
    let actual = transact(&launcher, &first);
    assert_eq!(
        serde_json::to_vec(&actual).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );
    let first_pid = recorded.pids();
    assert_eq!(first_pid.len(), 1);

    // Queue a successful prepare with the next ID before submitting a
    // different prepare. It cannot be that request's response.
    recorded.release();
    let end = Instant::now() + Duration::from_secs(5);
    while !recorded.dir.join("sent").exists() {
        assert!(
            Instant::now() < end,
            "fixture did not queue the extra frame"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let next = rejected_source();
    let expected = serve(CompileRequest::Prepare(next.clone()));
    let next = CompileRequest::Prepare(next);
    assert!(matches!(&expected, CompileResponse::Prepared(Err(_))));
    let actual = transact(&launcher, &next);
    assert_eq!(
        serde_json::to_vec(&actual).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );
    let pids = recorded.pids();
    assert_eq!(pids.len(), 2);
    assert_reaped(&first_pid);
    drop(launcher);
    assert_reaped(&pids);
}

#[test]
fn a_response_with_the_wrong_request_id_is_rejected() {
    let source = source("wrong ID fixture");
    let response = serve(CompileRequest::Prepare(source.clone()));
    let request = CompileRequest::Prepare(source);
    let recorded = RecordedWorker::new(Startup::InjectFrame {
        request: &request,
        response: &response,
        extra: false,
    });
    let result =
        recorded
            .launcher()
            .transact(&request, Instant::now() + Duration::from_secs(10), &|| {
                false
            });
    assert!(matches!(result, Err(ShaderHostError::Failed(reason))
        if reason == "shader response request ID mismatch: expected 1, got 2"));
    let pids = recorded.pids();
    assert_eq!(pids.len(), 1, "a fresh worker is not retried");
    assert_reaped(&pids);
}

#[test]
fn concurrent_requests_get_their_own_responses_and_retire_reaps_idle_workers() {
    let max_workers = RecordedWorker::new(Startup::Hold).launcher().max_workers();
    // One load below the cap (five when the cap is eight) and one at the cap.
    let below = max_workers.saturating_sub(1).min(5);
    for count in [below, max_workers].into_iter().filter(|&count| count > 0) {
        let recorded = RecordedWorker::new(Startup::Hold);
        let launcher = recorded.launcher();
        let barrier = Barrier::new(count + 1);
        thread::scope(|scope| {
            for index in 0..count {
                let launcher = &launcher;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    let source = source(&format!("parallel shader {index}"));
                    let expected = serve(CompileRequest::Prepare(source.clone()));
                    assert!(matches!(&expected, CompileResponse::Prepared(Ok(_))));
                    let actual = transact(launcher, &CompileRequest::Prepare(source));
                    assert_eq!(
                        serde_json::to_vec(&actual).unwrap(),
                        serde_json::to_vec(&expected).unwrap()
                    );
                });
            }
            barrier.wait();
            let start = Instant::now();
            while recorded.pids().len() < count && start.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(5));
            }
            let pids = recorded.pids();
            assert_eq!(pids.len(), count);
            for pid in pids {
                test_kill_process(pid).expect("all admitted workers are alive together");
            }
            if count == max_workers {
                let request = CompileRequest::Prepare(source("waiting contender"));
                let refused = launcher.transact(
                    &request,
                    Instant::now() + Duration::from_millis(100),
                    &|| false,
                );
                assert!(
                    matches!(refused, Err(ShaderHostError::Failed(reason)) if reason == DEADLINE)
                );
                let start = Instant::now();
                let cancelled =
                    launcher.transact(&request, start + Duration::from_secs(3), &|| {
                        start.elapsed() >= Duration::from_millis(100)
                    });
                assert!(
                    matches!(cancelled, Err(ShaderHostError::Failed(reason)) if reason == CANCELLED)
                );
                assert_eq!(
                    recorded.pids().len(),
                    max_workers,
                    "the contender over the cap did not spawn"
                );
            }
            recorded.release();
        });
        let pids = recorded.pids();
        assert_eq!(pids.len(), count);
        if count == max_workers {
            kill_process(pids[0], Signal::STOP).expect("one idle worker cannot respond to EOF");
            launcher
                .retire(Instant::now() + Duration::from_secs(1))
                .unwrap();
        } else {
            drop(launcher);
        }
        assert_reaped(&pids);
    }
}
