//! Test shader hosts for content tests. Process isolation is proven by the
//! `wlr-shader-worker` crate's own tests.
#![allow(dead_code)] // Each test crate uses a subset.

use std::collections::BTreeSet;
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use wlr_content::shader::{
    model::{CompileRequest, CompileResponse},
    with_scene_shader_prefetch_threads,
    worker::{ShaderCompileHost, ShaderHostError, serve},
};
use wlr_content::{ContentError, Scene, collect_warnings};

pub fn is_prefetch_thread() -> bool {
    std::thread::current().name() == Some("scene-shader-prefetch")
}

/// Runs the same pure compiler step as the isolated worker, in this process.
/// Only for first-party fixture shaders in tests; it is not an isolation
/// boundary. Request and response cross the same JSON encoding as the worker IPC.
pub struct InProcess;

impl ShaderCompileHost for InProcess {
    fn transact(
        &self,
        request: &CompileRequest,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        let check = || {
            if cancel() {
                Err(ShaderHostError::Failed(
                    "worker: cancelled: host requested stop".into(),
                ))
            } else if Instant::now() >= deadline {
                Err(ShaderHostError::Failed(
                    "worker: program_timeout: host/program deadline".into(),
                ))
            } else {
                Ok(())
            }
        };
        check()?;
        let bytes = serde_json::to_vec(request).expect("fixture request encodes");
        let request = serde_json::from_slice(&bytes).expect("fixture request decodes");
        let bytes = serde_json::to_vec(&serve(request)).expect("fixture response encodes");
        check()?;
        Ok(serde_json::from_slice(&bytes).expect("fixture response decodes"))
    }
}

/// Fails the test if a path that must stay before shader preparation reaches it.
pub struct NoCompile;

impl ShaderCompileHost for NoCompile {
    fn transact(
        &self,
        _: &CompileRequest,
        _: Instant,
        _: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        panic!("this test path must not reach shader compilation")
    }
}

#[derive(Default)]
struct PrepareCalls {
    pool: BTreeSet<String>,
    loader: BTreeSet<String>,
    compiled: BTreeSet<String>,
}

#[derive(Default)]
struct CountingHost<'a> {
    wait_for: Option<&'a str>,
    calls: Mutex<PrepareCalls>,
    completed: Condvar,
}

impl ShaderCompileHost for CountingHost<'_> {
    fn transact(
        &self,
        request: &CompileRequest,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        if let CompileRequest::Compile { pipeline, .. } = request {
            let mut calls = self.calls.lock().expect("fixture Prepare counts poisoned");
            if let Some(label) = self.wait_for {
                // Keep a loader Compile in flight until a later Prepare has
                // run on the pool, independent of OS thread scheduling.
                let (guard, _) = self
                    .completed
                    .wait_timeout_while(
                        calls,
                        deadline.saturating_duration_since(Instant::now()),
                        |calls| !calls.pool.contains(label),
                    )
                    .expect("fixture Prepare counts poisoned while waiting");
                calls = guard;
                assert!(calls.pool.contains(label), "pool never prepared {label}");
            }
            calls.compiled.insert(pipeline.label.clone());
        }
        let mut response = InProcess.transact(request, deadline, cancel)?;
        if let CompileRequest::Prepare(source) = request {
            let mut calls = self.calls.lock().expect("fixture Prepare counts poisoned");
            if is_prefetch_thread() {
                calls.pool.insert(source.label.clone());
                self.completed.notify_all();
            } else {
                calls.loader.insert(source.label.clone());
            }
        }
        if let CompileResponse::Compiled(Ok(program)) = &mut response {
            // Wall-clock compiler timing is telemetry in the otherwise stable Scene Debug.
            program.elapsed_micros = 0;
        }
        Ok(response)
    }
}

pub fn assert_prefetch_parity(
    load: impl Fn(&(dyn ShaderCompileHost + Sync)) -> Result<Scene, ContentError>,
    wait_for: Option<&str>,
) {
    let load_with = |threads, host: &CountingHost<'_>| {
        let (scene, warnings) =
            collect_warnings(|| with_scene_shader_prefetch_threads(threads, || load(host)));
        (format!("{:?}", scene.unwrap()), warnings)
    };
    let serial = load_with(0, &CountingHost::default());
    assert_eq!(load_with(1, &CountingHost::default()), serial);
    let parallel_host = CountingHost {
        wait_for,
        ..CountingHost::default()
    };
    assert_eq!(load_with(4, &parallel_host), serial);
    if let Some(label) = wait_for {
        let calls = parallel_host
            .calls
            .into_inner()
            .expect("fixture Prepare counts poisoned");
        let hits = calls
            .pool
            .difference(&calls.loader)
            .filter(|label| calls.compiled.contains(*label))
            .count();
        assert!(hits > 0, "no compiled pass used a prefetched Prepare");
        assert!(calls.compiled.contains(label) && !calls.loader.contains(label));
    }
}
