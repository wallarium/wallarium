use std::sync::atomic::AtomicUsize;

use super::*;
use crate::shader::model::SpikeError;

#[test]
fn helper_count_uses_worker_cpus_or_available_parallelism() {
    for (cpus, available, expected) in [
        (Some(14), 16, 4),
        (Some(3), 16, 2),
        (Some(1), 16, 0),
        (None, 1, 0),
        (None, 2, 1),
        (None, 16, 4),
    ] {
        assert_eq!(
            helper_count(cpus, available),
            expected,
            "{cpus:?}, {available}"
        );
    }
}

fn request(label: &str) -> CompileRequest {
    CompileRequest::Prepare(source(label))
}

fn source(label: &str) -> SourceProgram {
    SourceProgram {
        label: label.into(),
        vertex: String::new(),
        fragment: String::new(),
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

fn comparison(label: &str) -> Box<Comparison> {
    Box::new(Comparison {
        supplied: source(label),
        reference: source("reference"),
    })
}

fn compare(label: &str) -> CompileRequest {
    CompileRequest::Compare(comparison(label))
}

/// The response of the request's own kind.
fn answer(request: &CompileRequest, detail: &str) -> CompileResponse {
    let error = SpikeError::new("fixture", "probe", detail);
    match request {
        CompileRequest::Compare(_) => CompileResponse::Compared(Err(error)),
        _ => CompileResponse::Prepared(Err(error)),
    }
}

fn plan(labels: &[&str]) -> Plan {
    let mut plan = Plan::default();
    for label in labels {
        let CompileRequest::Prepare(source) = request(label) else {
            unreachable!();
        };
        assert!(plan.push(source));
    }
    plan
}

fn options(host: &(dyn ShaderCompileHost + Sync)) -> SceneLoadOptions<'_> {
    SceneLoadOptions {
        shader_host: host,
        deadline: Instant::now() + Duration::from_secs(5),
        cancel: &|| false,
    }
}

fn run_worker(host: &PrefetchHost<'_>) {
    thread::scope(|scope| scope.spawn(|| host.run_worker(1)).join().unwrap());
}

#[derive(Debug)]
struct Cleanup {
    retired: Arc<AtomicUsize>,
    fail_first: bool,
}

impl ShaderWorkerCleanup for Cleanup {
    fn retry_retire(&mut self, _: Instant) -> Result<(), CleanupError> {
        if std::mem::take(&mut self.fail_first) {
            return Err(CleanupError {
                reason: "still running".into(),
            });
        }
        self.retired.fetch_add(1, Relaxed);
        Ok(())
    }
}

struct Probe {
    loader: thread::ThreadId,
    loader_calls: AtomicUsize,
    worker_calls: AtomicUsize,
    loader_deadline: Mutex<Option<Instant>>,
    speculative: Speculative,
}

enum Speculative {
    Answered,
    Failed,
    Unconfirmed(Arc<AtomicUsize>),
}

impl Probe {
    fn new(speculative: Speculative) -> Self {
        Self {
            loader: thread::current().id(),
            loader_calls: AtomicUsize::new(0),
            worker_calls: AtomicUsize::new(0),
            loader_deadline: Mutex::new(None),
            speculative,
        }
    }
}

impl ShaderCompileHost for Probe {
    fn transact(
        &self,
        request: &CompileRequest,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        if thread::current().id() == self.loader {
            self.loader_calls.fetch_add(1, Relaxed);
            *self
                .loader_deadline
                .lock()
                .expect("fixture deadline poisoned") = Some(deadline);
            return Ok(answer(
                request,
                if cancel() {
                    "loader cancel"
                } else {
                    "loader result"
                },
            ));
        }
        self.worker_calls.fetch_add(1, Relaxed);
        match &self.speculative {
            Speculative::Answered => Ok(answer(request, "pool result")),
            Speculative::Failed => Err(ShaderHostError::Failed("speculative failure".into())),
            Speculative::Unconfirmed(retired) => Err(ShaderHostError::CleanupUnconfirmed {
                reason: "speculative cleanup".into(),
                cleanup: Box::new(Cleanup {
                    retired: Arc::clone(retired),
                    fail_first: false,
                }),
            }),
        }
    }
}

#[test]
fn loader_claims_a_queued_key_and_the_pool_skips_it() {
    let inner = Probe::new(Speculative::Failed);
    let options = options(&inner);
    let host = PrefetchHost::new(&options, plan(&["first", "first"]), true);
    assert!(matches!(
        host.transact(&request("first"), options.deadline, options.cancel),
        Ok(CompileResponse::Prepared(Err(error))) if error.detail == "loader result"
    ));
    run_worker(&host);
    assert_eq!(inner.loader_calls.load(Relaxed), 1);
    assert_eq!(inner.worker_calls.load(Relaxed), 0);
}

#[test]
fn same_label_with_different_request_bytes_misses() {
    let inner = Probe::new(Speculative::Failed);
    let options = options(&inner);
    let host = PrefetchHost::new(&options, plan(&["first"]), true);
    let mut changed = request("first");
    let CompileRequest::Prepare(source) = &mut changed else {
        unreachable!();
    };
    source.vertex.push_str("changed vertex stage");
    host.transact(&changed, options.deadline, options.cancel)
        .unwrap();
    run_worker(&host);
    assert_eq!(inner.loader_calls.load(Relaxed), 1);
    assert_eq!(inner.worker_calls.load(Relaxed), 1);
}

#[test]
fn failed_speculation_retries_with_the_loader_cancel_and_deadline() {
    let inner = Probe::new(Speculative::Failed);
    let options = options(&inner);
    let host = PrefetchHost::new(&options, plan(&["first"]), true);
    run_worker(&host);
    let deadline = Instant::now() + Duration::from_secs(2);
    assert!(matches!(
        host.transact(&request("first"), deadline, &|| true),
        Ok(CompileResponse::Prepared(Err(error))) if error.detail == "loader cancel"
    ));
    assert_eq!(
        *inner
            .loader_deadline
            .lock()
            .expect("fixture deadline poisoned"),
        Some(deadline)
    );
    assert_eq!(inner.loader_calls.load(Relaxed), 1);
    assert_eq!(inner.worker_calls.load(Relaxed), 1);
}

#[test]
fn unconfirmed_result_transfers_its_owner_without_retrying_prepare() {
    let retired = Arc::new(AtomicUsize::new(0));
    let inner = Probe::new(Speculative::Unconfirmed(Arc::clone(&retired)));
    let options = options(&inner);
    let host = PrefetchHost::new(&options, plan(&["first"]), true);
    run_worker(&host);
    let Err(ShaderHostError::CleanupUnconfirmed {
        reason,
        mut cleanup,
    }) = host.transact(&request("first"), options.deadline, options.cancel)
    else {
        panic!("the owner must be handed to the loader");
    };
    assert_eq!(reason, "speculative cleanup");
    assert_eq!(inner.loader_calls.load(Relaxed), 0);
    assert!(host.reconcile(Ok(())).is_ok());
    cleanup.retry_retire(options.deadline).unwrap();
    assert_eq!(retired.load(Relaxed), 1);
}

#[test]
fn planned_compare_is_served_from_the_pool() {
    let inner = Probe::new(Speculative::Answered);
    let options = options(&inner);
    let mut plan = Plan::default();
    assert!(plan.push_compare(comparison("particle")));
    let host = PrefetchHost::new(&options, plan, true);
    run_worker(&host);
    assert!(matches!(
        host.transact(&compare("particle"), options.deadline, options.cancel),
        Ok(CompileResponse::Compared(Err(error))) if error.detail == "pool result"
    ));
    assert_eq!(inner.worker_calls.load(Relaxed), 1);
    assert_eq!(inner.loader_calls.load(Relaxed), 0);
}

#[test]
fn identical_compares_are_planned_once() {
    let inner = Probe::new(Speculative::Answered);
    let options = options(&inner);
    let mut plan = Plan::default();
    assert!(plan.push_compare(comparison("particle")));
    assert!(plan.push_compare(comparison("particle")));
    assert_eq!(plan.jobs.len(), 1);
    let host = PrefetchHost::new(&options, plan, true);
    run_worker(&host);
    for _ in 0..2 {
        host.transact(&compare("particle"), options.deadline, options.cancel)
            .unwrap();
    }
    assert_eq!(inner.worker_calls.load(Relaxed), 1);
    assert_eq!(inner.loader_calls.load(Relaxed), 0);
}

#[test]
fn failed_compare_speculation_retries_with_the_loader_cancel_and_deadline() {
    let inner = Probe::new(Speculative::Failed);
    let options = options(&inner);
    let mut plan = Plan::default();
    assert!(plan.push_compare(comparison("particle")));
    let host = PrefetchHost::new(&options, plan, true);
    run_worker(&host);
    let deadline = Instant::now() + Duration::from_secs(2);
    assert!(matches!(
        host.transact(&compare("particle"), deadline, &|| true),
        Ok(CompileResponse::Compared(Err(error))) if error.detail == "loader cancel"
    ));
    assert_eq!(
        *inner
            .loader_deadline
            .lock()
            .expect("fixture deadline poisoned"),
        Some(deadline)
    );
    assert_eq!(inner.loader_calls.load(Relaxed), 1);
    assert_eq!(inner.worker_calls.load(Relaxed), 1);
}

#[test]
fn unconfirmed_compare_hands_its_owner_on_under_the_supplied_label() {
    let retired = Arc::new(AtomicUsize::new(0));
    let inner = Probe::new(Speculative::Unconfirmed(Arc::clone(&retired)));
    let options = options(&inner);
    let mut plan = Plan::default();
    assert!(plan.push_compare(comparison("shaders/genericparticle")));
    let host = PrefetchHost::new(&options, plan, true);
    run_worker(&host);
    let Err(ContentError::ShaderWorkerCleanupUnconfirmed {
        asset, mut cleanup, ..
    }) = host.reconcile(Ok(()))
    else {
        panic!("an unconsumed owner prevents a clean return");
    };
    assert_eq!(asset, "shaders/genericparticle");
    cleanup.retry_retire(options.deadline).unwrap();
    assert_eq!(retired.load(Relaxed), 1);
}

#[test]
fn unconsumed_owners_join_the_loader_owner_even_when_one_retry_fails() {
    let retired = Arc::new(AtomicUsize::new(0));
    let inner = Probe::new(Speculative::Unconfirmed(Arc::clone(&retired)));
    let options = options(&inner);
    let host = PrefetchHost::new(&options, plan(&["second", "third"]), true);
    run_worker(&host);
    run_worker(&host);
    let Err(ContentError::ShaderWorkerCleanupUnconfirmed {
        asset,
        reason,
        mut cleanup,
        load_error,
    }) = host.reconcile::<()>(Err(ContentError::ShaderWorkerCleanupUnconfirmed {
        asset: "first".into(),
        reason: "loader cleanup".into(),
        cleanup: Box::new(Cleanup {
            retired: Arc::clone(&retired),
            fail_first: true,
        }),
        load_error: Some(Box::new(crate::unsupported(
            "materials/a.json",
            "unsupported blend mode",
        ))),
    }))
    else {
        panic!("all cleanup owners must survive reconciliation");
    };
    assert_eq!(asset, "first");
    assert_eq!(reason, "loader cleanup");
    assert!(matches!(
        load_error.as_deref(),
        Some(ContentError::Unsupported { asset, feature })
            if asset == "materials/a.json" && feature == "unsupported blend mode"
    ));
    assert!(cleanup.retry_retire(options.deadline).is_err());
    assert_eq!(retired.load(Relaxed), 2);
    cleanup.retry_retire(options.deadline).unwrap();
    assert_eq!(retired.load(Relaxed), 3);
}

#[test]
fn unconsumed_owner_replaces_an_otherwise_successful_load() {
    let retired = Arc::new(AtomicUsize::new(0));
    let inner = Probe::new(Speculative::Unconfirmed(Arc::clone(&retired)));
    let options = options(&inner);
    let host = PrefetchHost::new(&options, plan(&["first"]), true);
    run_worker(&host);
    let Err(ContentError::ShaderWorkerCleanupUnconfirmed {
        asset,
        reason,
        mut cleanup,
        load_error,
    }) = host.reconcile(Ok(()))
    else {
        panic!("an unconsumed owner prevents a clean return");
    };
    assert_eq!(asset, "first");
    assert_eq!(reason, "speculative cleanup");
    assert!(load_error.is_none());
    cleanup.retry_retire(options.deadline).unwrap();
    assert_eq!(retired.load(Relaxed), 1);
}

#[test]
fn unconsumed_owner_preserves_the_loader_error_and_asset() {
    let retired = Arc::new(AtomicUsize::new(0));
    let inner = Probe::new(Speculative::Unconfirmed(Arc::clone(&retired)));
    let options = options(&inner);
    let host = PrefetchHost::new(&options, plan(&["speculative-effect.json"]), true);
    run_worker(&host);

    let loader_error = crate::unsupported("materials/a.json", "unsupported blend mode");
    let loader_text = loader_error.to_string();
    let Err(ContentError::ShaderWorkerCleanupUnconfirmed {
        asset,
        reason,
        mut cleanup,
        load_error,
    }) = host.reconcile::<()>(Err(loader_error))
    else {
        panic!("the speculative cleanup owner must reach the host");
    };
    assert_eq!(asset, "materials/a.json");
    assert!(matches!(
        load_error.as_deref(),
        Some(ContentError::Unsupported { asset, feature })
            if asset == "materials/a.json" && feature == "unsupported blend mode"
    ));
    assert_eq!(
        reason,
        format!(
            "{loader_text}. Speculative shader worker retirement was unconfirmed (speculative cleanup)"
        )
    );
    assert_eq!(retired.load(Relaxed), 0);
    cleanup.retry_retire(options.deadline).unwrap();
    assert_eq!(retired.load(Relaxed), 1);
}

#[test]
fn leaving_the_load_cancels_and_joins_an_in_flight_worker() {
    use std::sync::mpsc;

    struct InFlight {
        started: mpsc::Sender<()>,
        observed_cancel: AtomicBool,
    }

    impl ShaderCompileHost for InFlight {
        fn transact(
            &self,
            _: &CompileRequest,
            deadline: Instant,
            cancel: &dyn Fn() -> bool,
        ) -> Result<CompileResponse, ShaderHostError> {
            self.started.send(()).unwrap();
            while Instant::now() < deadline {
                if cancel() {
                    self.observed_cancel.store(true, Relaxed);
                    break;
                }
                thread::park_timeout(Duration::from_millis(1));
            }
            Err(ShaderHostError::Failed("fixture stopped".into()))
        }
    }

    for load_succeeds in [true, false] {
        let (started, signal) = mpsc::channel();
        let inner = InFlight {
            started,
            observed_cancel: AtomicBool::new(false),
        };
        let options = options(&inner);
        let helpers = with_scene_shader_prefetch_threads(1, Helpers::for_scene);
        let result = plan(&["running", "queued"]).load(Some(&options), helpers, |_| {
            signal.recv_timeout(Duration::from_secs(5)).unwrap();
            if load_succeeds {
                Ok(())
            } else {
                Err(crate::invalid("scene.json", "fixture error"))
            }
        });
        assert_eq!(result.is_ok(), load_succeeds);
        assert!(inner.observed_cancel.load(Relaxed));
        assert!(matches!(signal.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }
}

fn hit(
    host: &PrefetchHost<'_>,
    options: &SceneLoadOptions<'_>,
    request: &CompileRequest,
) -> String {
    match host.transact(request, options.deadline, options.cancel) {
        Ok(CompileResponse::Prepared(Err(error))) => error.detail,
        _ => panic!("fixture answers every Prepare with its detail"),
    }
}

#[test]
fn a_helper_out_of_jobs_waits_for_the_extension_and_runs_it() {
    let inner = Probe::new(Speculative::Answered);
    let options = options(&inner);
    let host = PrefetchHost::new(&options, Plan::default(), false);
    thread::scope(|scope| {
        let helper = scope.spawn(|| host.run_worker(1));
        Extension(&host).extend(plan(&["late"]));
        helper.join().unwrap();
    });
    assert_eq!(inner.worker_calls.load(Relaxed), 1);
    assert_eq!(hit(&host, &options, &request("late")), "pool result");
    assert_eq!(inner.loader_calls.load(Relaxed), 0);
}

#[test]
fn a_guess_the_exact_plan_repeats_runs_once() {
    let inner = Probe::new(Speculative::Answered);
    let options = options(&inner);
    let host = PrefetchHost::new(&options, plan(&["guess"]), false);
    thread::scope(|scope| {
        let helper = scope.spawn(|| host.run_worker(1));
        Extension(&host).extend(plan(&["guess", "late"]));
        helper.join().unwrap();
    });
    assert_eq!(inner.worker_calls.load(Relaxed), 2);
    for label in ["guess", "late"] {
        assert_eq!(hit(&host, &options, &request(label)), "pool result");
    }
    assert_eq!(inner.loader_calls.load(Relaxed), 0);
}

#[test]
fn a_dropped_guess_is_not_run_and_answers_no_other_request() {
    let inner = Probe::new(Speculative::Answered);
    let options = options(&inner);
    let host = PrefetchHost::new(&options, plan(&["guess"]), false);
    Extension(&host).extend(plan(&["real"]));
    run_worker(&host);
    assert_eq!(inner.worker_calls.load(Relaxed), 1);
    assert_eq!(hit(&host, &options, &request("real")), "pool result");
    let mut changed = request("guess");
    let CompileRequest::Prepare(source) = &mut changed else {
        unreachable!();
    };
    source.fragment.push_str("post-init fragment");
    assert_eq!(hit(&host, &options, &changed), "loader result");
    assert_eq!(hit(&host, &options, &request("guess")), "loader result");
    assert_eq!(inner.loader_calls.load(Relaxed), 2);
    assert_eq!(inner.worker_calls.load(Relaxed), 1);
}

#[test]
fn leaving_an_unextended_load_wakes_and_joins_waiting_helpers() {
    use std::sync::mpsc;

    let (done, finished) = mpsc::channel();
    // Not scoped: a helper that missed its wakeup must fail the test, not hang it.
    thread::spawn(move || {
        for _ in 0..50 {
            let inner = Probe::new(Speculative::Answered);
            let options = options(&inner);
            let helpers = with_scene_shader_prefetch_threads(2, Helpers::for_scene);
            plan(&["guess"])
                .load_extendable(&options, helpers, |options, _| {
                    options
                        .shader_host
                        .transact(&request("guess"), options.deadline, options.cancel)
                        .map(drop)
                        .map_err(|_| crate::invalid("scene.json", "fixture transact"))
                })
                .unwrap();
        }
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(Duration::from_secs(30))
        .expect("every load returns once its helpers are woken and joined");
}
