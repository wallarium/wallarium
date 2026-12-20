//! Scene-scoped worker pool for exact Prepare and Compare requests and embedded TEX mips.

use std::cell::Cell;
use std::collections::{HashMap, hash_map::Entry as MapEntry};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use wlr_cpu::WorkerSet;

use super::model::{Comparison, CompileRequest, CompileResponse, SourceProgram};
use super::worker::{
    CleanupError, PROGRAM_SECONDS, ShaderCompileHost, ShaderHostError, ShaderWorkerCleanup,
};
use crate::assets::Assets;
use crate::load_trace::{self, Phase};
use crate::texture::prefetch::{DecodeJob, TextureMemo, TexturePlan, with_loader_memo};
use crate::{ContentError, SceneLoadOptions};

const THREAD_NAME: &str = "scene-shader-prefetch";
const MAX_THREADS: usize = 4;
const MEMO_BYTES: usize = 64 << 20;

thread_local! {
    static TEST_THREADS: Cell<Option<usize>> = const { Cell::new(None) };
    static TEST_MEMO_BYTES: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Overrides the pool size for fixture loads on this thread and skips affinity pinning.
/// Zero bypasses prefetch.
#[doc(hidden)]
pub fn with_scene_shader_prefetch_threads<T>(threads: usize, load: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_THREADS.set(self.0);
        }
    }
    let _restore = Restore(TEST_THREADS.replace(Some(threads.min(MAX_THREADS))));
    load()
}

#[derive(Default)]
pub(crate) struct Helpers {
    count: usize,
    workers: Option<WorkerSet>,
}

impl Helpers {
    /// Counts one CPU toward the loader, using the worker set when it supplies a mask.
    pub(crate) fn for_scene() -> Self {
        if let Some(count) = TEST_THREADS.get() {
            return Self {
                count,
                workers: None,
            };
        }
        let workers = wlr_cpu::worker_set(MAX_THREADS + 1);
        let count = match &workers.cpus {
            Some(_) => helper_count(Some(workers.threads), 0),
            None => helper_count(
                None,
                thread::available_parallelism().map_or(1, |cores| cores.get()),
            ),
        };
        Self {
            count,
            workers: Some(workers),
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.count > 0
    }
}

fn helper_count(cpus: Option<usize>, available: usize) -> usize {
    cpus.unwrap_or(available).saturating_sub(1).min(MAX_THREADS)
}

/// Overrides the shader memo budget for fixture loads on this thread.
#[doc(hidden)]
pub fn with_scene_shader_prefetch_budget<T>(bytes: usize, load: impl FnOnce() -> T) -> T {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_MEMO_BYTES.set(self.0);
        }
    }
    let _restore = Restore(TEST_MEMO_BYTES.replace(Some(bytes.min(MEMO_BYTES))));
    load()
}

struct MemoBudget {
    remaining: usize,
}

impl Default for MemoBudget {
    fn default() -> Self {
        Self {
            remaining: TEST_MEMO_BYTES.get().unwrap_or(MEMO_BYTES),
        }
    }
}

impl MemoBudget {
    fn reserve(&mut self, bytes: usize) -> bool {
        let Some(remaining) = self.remaining.checked_sub(bytes) else {
            return false;
        };
        self.remaining = remaining;
        true
    }
}

#[derive(Default)]
pub(crate) struct Plan {
    keys: HashMap<Box<[u8]>, usize>,
    entries: Vec<Entry>,
    textures: TexturePlan,
    jobs: Vec<Job>,
    budget: MemoBudget,
}

impl Plan {
    #[cfg(test)]
    pub(crate) fn with_texture_for_test(textures: TexturePlan, index: usize) -> Self {
        Self {
            textures,
            jobs: vec![Job::Texture(index)],
            ..Self::default()
        }
    }

    /// Returns false when the plan has reached its byte budget.
    pub(crate) fn push(&mut self, source: SourceProgram) -> bool {
        self.push_request(CompileRequest::Prepare(source))
    }

    /// Returns false when the plan has reached its byte budget.
    pub(crate) fn push_compare(&mut self, comparison: Box<Comparison>) -> bool {
        self.push_request(CompileRequest::Compare(comparison))
    }

    fn push_request(&mut self, request: CompileRequest) -> bool {
        let Ok(key) = serde_json::to_vec(&request) else {
            return true;
        };
        if let MapEntry::Vacant(slot) = self.keys.entry(key.into_boxed_slice()) {
            if !self.budget.reserve(slot.key().len()) {
                return false;
            }
            let index = self.entries.len();
            slot.insert(index);
            self.entries.push(Entry::Queued(Box::new(request)));
            self.jobs.push(Job::Request(index));
        }
        true
    }

    pub(crate) fn push_texture(&mut self, assets: &Assets, path: &str) {
        if let Some(index) = self.textures.push_asset(assets, path) {
            self.jobs.push(Job::Texture(index));
        }
    }

    pub(crate) fn load<T>(
        self,
        options: Option<&SceneLoadOptions<'_>>,
        helpers: Helpers,
        load: impl FnOnce(Option<&SceneLoadOptions<'_>>) -> Result<T, ContentError>,
    ) -> Result<T, ContentError> {
        let Some(options) = options.filter(|_| helpers.is_enabled()) else {
            return with_loader_memo(None, || load(options));
        };
        self.run(options, helpers, true, |options, _| load(Some(options)))
    }

    /// Opens the pool on this plan while the rest of the load is unknown.
    /// Helpers that run out of jobs wait until `load` calls
    /// [`Extension::extend`] or returns.
    pub(crate) fn load_extendable<T>(
        self,
        options: &SceneLoadOptions<'_>,
        helpers: Helpers,
        load: impl FnOnce(&SceneLoadOptions<'_>, &Extension<'_>) -> Result<T, ContentError>,
    ) -> Result<T, ContentError> {
        self.run(options, helpers, false, load)
    }

    fn run<T>(
        self,
        options: &SceneLoadOptions<'_>,
        helpers: Helpers,
        sealed: bool,
        load: impl FnOnce(&SceneLoadOptions<'_>, &Extension<'_>) -> Result<T, ContentError>,
    ) -> Result<T, ContentError> {
        let pool_size = helpers.count;
        // An open plan may still grow, so it gets every helper.
        let threads = if sealed {
            pool_size.min(self.jobs.len())
        } else {
            pool_size
        };
        let host = PrefetchHost::new(options, self, sealed);
        load_trace::mark("scene-prefetch-begin");
        let result = thread::scope(|scope| {
            let _finish = FinishOnDrop(&host);
            for _ in 0..threads {
                if thread::Builder::new()
                    .name(THREAD_NAME.into())
                    .spawn_scoped(scope, || {
                        if let Some(workers) = &helpers.workers {
                            workers.pin_current_thread();
                        }
                        host.run_worker(pool_size);
                    })
                    .is_err()
                {
                    // The loader can claim every queued key itself.
                    break;
                }
            }
            let options = SceneLoadOptions {
                shader_host: &host,
                deadline: options.deadline,
                cancel: options.cancel,
            };
            let extension = Extension(&host);
            with_loader_memo(Some(&host.textures), || load(&options, &extension))
        });
        host.reconcile(result)
    }
}

/// The open pool of a load whose full plan is known only part-way through.
pub(crate) struct Extension<'a>(&'a PrefetchHost<'a>);

impl Extension<'_> {
    /// Adds the requests and textures of `plan` that the pool does not hold
    /// yet, drops queued guesses the plan no longer asks for, and seals the
    /// pool: helpers then stop once the jobs run out.
    pub(crate) fn extend(&self, plan: Plan) {
        self.0.extend(plan);
    }
}

struct Unconfirmed {
    asset: String,
    reason: String,
    cleanup: Box<dyn ShaderWorkerCleanup>,
}

enum Entry {
    Queued(Box<CompileRequest>),
    Running,
    DoneOk(Arc<CompileResponse>),
    DoneFailed,
    Unconfirmed(Unconfirmed),
}

#[derive(Clone, Copy)]
enum Job {
    Request(usize),
    Texture(usize),
}

enum ClaimedJob {
    Request(usize, Box<CompileRequest>),
    Texture(usize, DecodeJob),
}

struct Memo {
    keys: HashMap<Box<[u8]>, usize>,
    entries: Vec<Entry>,
    jobs: Vec<Job>,
    next: usize,
    /// No extension will add jobs: a helper without a job leaves instead of
    /// waiting. Independent of `finished`, which ends the pool at any point.
    sealed: bool,
    budget: MemoBudget,
    compiles: HashMap<Box<[u8]>, Arc<CompileResponse>>,
}

struct PrefetchHost<'a> {
    options: &'a SceneLoadOptions<'a>,
    memo: Mutex<Memo>,
    textures: Arc<TextureMemo>,
    completed: Condvar,
    finished: AtomicBool,
}

struct FinishOnDrop<'a, 'host>(&'a PrefetchHost<'host>);

impl Drop for FinishOnDrop<'_, '_> {
    fn drop(&mut self) {
        // Under the memo lock, so a helper between its check and its wait
        // cannot miss the wakeup. A poisoned lock still excludes that helper.
        let guard = self.0.memo.lock();
        self.0.finished.store(true, Relaxed);
        drop(guard);
        self.0.completed.notify_all();
    }
}

impl<'a> PrefetchHost<'a> {
    fn new(options: &'a SceneLoadOptions<'a>, plan: Plan, sealed: bool) -> Self {
        Self {
            options,
            memo: Mutex::new(Memo {
                keys: plan.keys,
                entries: plan.entries,
                jobs: plan.jobs,
                next: 0,
                sealed,
                budget: plan.budget,
                compiles: HashMap::new(),
            }),
            textures: Arc::new(TextureMemo::new(plan.textures)),
            completed: Condvar::new(),
            finished: AtomicBool::new(false),
        }
    }

    fn next_job(&self, pool_size: usize) -> Option<ClaimedJob> {
        let mut memo = self.memo.lock().expect("shader prefetch memo poisoned");
        while !self.finished.load(Relaxed) {
            let Some(&job) = memo.jobs.get(memo.next) else {
                if memo.sealed {
                    return None;
                }
                memo = self
                    .completed
                    .wait(memo)
                    .expect("shader prefetch memo poisoned while waiting for the full plan");
                continue;
            };
            memo.next += 1;
            match job {
                Job::Request(index) => {
                    if matches!(memo.entries[index], Entry::Queued(_))
                        && let Entry::Queued(request) =
                            std::mem::replace(&mut memo.entries[index], Entry::Running)
                    {
                        return Some(ClaimedJob::Request(index, request));
                    }
                }
                Job::Texture(index) => {
                    // Leave over-budget jobs queued for the loader and keep
                    // shader workers available for the rest of the plan.
                    if let Some(mip) = self.textures.start(index, pool_size) {
                        return Some(ClaimedJob::Texture(index, mip));
                    }
                }
            }
        }
        None
    }

    fn extend(&self, plan: Plan) {
        let Plan {
            keys,
            entries,
            textures,
            jobs,
            budget: _,
        } = plan;
        let textures = self.textures.extend(textures);
        let mut plan_keys = vec![None; entries.len()];
        for (key, index) in keys {
            plan_keys[index] = Some(key);
        }
        let mut entries: Vec<Option<Entry>> = entries.into_iter().map(Some).collect();
        let mut memo = self.memo.lock().expect("shader prefetch memo poisoned");
        let guessed = memo.entries.len();
        let mut wanted = vec![false; guessed];
        let Memo {
            keys: known,
            entries: known_entries,
            jobs: known_jobs,
            budget,
            ..
        } = &mut *memo;
        for job in jobs {
            match job {
                Job::Request(index) => {
                    let (Some(key), Some(entry)) = (plan_keys[index].take(), entries[index].take())
                    else {
                        continue;
                    };
                    if let Some(&known) = known.get(&key) {
                        // The guess already holds this exact request.
                        if let Some(wanted) = wanted.get_mut(known) {
                            *wanted = true;
                        }
                    } else if budget.reserve(key.len()) {
                        known.insert(key, known_entries.len());
                        known_jobs.push(Job::Request(known_entries.len()));
                        known_entries.push(entry);
                    }
                }
                Job::Texture(index) => {
                    if let Some(Some(index)) = textures.get(index) {
                        known_jobs.push(Job::Texture(*index));
                    }
                }
            }
        }
        for (entry, wanted) in known_entries.iter_mut().zip(wanted) {
            if !wanted && matches!(entry, Entry::Queued(_)) {
                // A guess the load will not ask for: helpers skip it, and a
                // loader that asks anyway runs it itself.
                *entry = Entry::DoneFailed;
            }
        }
        memo.sealed = true;
        drop(memo);
        self.completed.notify_all();
    }

    fn complete(&self, index: usize, entry: Entry) {
        self.memo
            .lock()
            .expect("shader prefetch memo poisoned")
            .entries[index] = entry;
        self.completed.notify_all();
    }

    fn complete_response(
        &self,
        index: usize,
        response_bytes: Option<usize>,
        response: impl FnOnce() -> CompileResponse,
    ) {
        let mut memo = self.memo.lock().expect("shader prefetch memo poisoned");
        memo.entries[index] = if response_bytes.is_some_and(|bytes| memo.budget.reserve(bytes)) {
            Entry::DoneOk(Arc::new(response()))
        } else {
            Entry::DoneFailed
        };
        self.completed.notify_all();
    }

    fn run_worker(&self, pool_size: usize) {
        let cancel = || self.finished.load(Relaxed) || (self.options.cancel)();
        while !cancel() && Instant::now() < self.options.deadline {
            let Some(job) = self.next_job(pool_size) else {
                break;
            };
            let (index, request) = match job {
                ClaimedJob::Request(index, request) => (index, request),
                ClaimedJob::Texture(index, job) => {
                    self.textures
                        .run(index, job, self.options.deadline, &cancel);
                    continue;
                }
            };
            let deadline = self
                .options
                .deadline
                .min(Instant::now() + Duration::from_secs(PROGRAM_SECONDS));
            // Publish a terminal state even if the host panics so the loader
            // cannot get stuck in the condvar before the scope joins this worker.
            let result = catch_unwind(AssertUnwindSafe(|| {
                let _trace = load_trace::span(Phase::ShaderPrefetch);
                self.options
                    .shader_host
                    .transact(&request, deadline, &cancel)
            }));
            let entry = match result {
                Ok(Ok(response)) => {
                    self.complete_response(index, serialized_response_len(&response), || response);
                    continue;
                }
                Ok(Err(ShaderHostError::Failed(_) | ShaderHostError::Unsupported(_))) => {
                    Entry::DoneFailed
                }
                Ok(Err(ShaderHostError::CleanupUnconfirmed { reason, cleanup })) => {
                    let asset = match *request {
                        CompileRequest::Prepare(source) => source.label,
                        CompileRequest::Compare(comparison) => comparison.supplied.label,
                        CompileRequest::Compile { .. } => {
                            unreachable!("the prefetch plan queues no Compile")
                        }
                    };
                    Entry::Unconfirmed(Unconfirmed {
                        asset,
                        reason,
                        cleanup,
                    })
                }
                Err(panic) => {
                    self.complete(index, Entry::DoneFailed);
                    resume_unwind(panic);
                }
            };
            // An unconfirmed child still occupies this worker's slot.
            let unconfirmed = matches!(entry, Entry::Unconfirmed(_));
            self.complete(index, entry);
            if unconfirmed {
                break;
            }
        }
    }

    fn compile(
        &self,
        request: &CompileRequest,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        let transact = || self.options.shader_host.transact(request, deadline, cancel);
        let Ok(key) = serde_json::to_vec(request) else {
            return transact();
        };
        let cached = self
            .memo
            .lock()
            .expect("shader prefetch memo poisoned")
            .compiles
            .get(key.as_slice())
            .cloned();
        if let Some(response) = cached {
            if cancel() || Instant::now() >= deadline {
                return transact();
            }
            load_trace::count(Phase::ShaderCompileDedup);
            return Ok((*response).clone());
        }
        let response = transact()?;
        if matches!(
            response,
            CompileResponse::Compiled(Ok(_)) | CompileResponse::Compared(_)
        ) && let Some(bytes) = serialized_response_len(&response)
        {
            let mut memo = self.memo.lock().expect("shader prefetch memo poisoned");
            let Memo {
                compiles, budget, ..
            } = &mut *memo;
            if let MapEntry::Vacant(slot) = compiles.entry(key.into_boxed_slice())
                && budget.reserve(slot.key().len().saturating_add(bytes))
            {
                slot.insert(Arc::new(response.clone()));
            }
        }
        Ok(response)
    }

    fn reconcile<T>(self, result: Result<T, ContentError>) -> Result<T, ContentError> {
        let memo = self
            .memo
            .into_inner()
            .expect("shader prefetch memo poisoned");
        let mut pending = memo.entries.into_iter().filter_map(|entry| match entry {
            Entry::Unconfirmed(owner) => Some(owner),
            _ => None,
        });
        let Some(first) = pending.next() else {
            return result;
        };
        let (asset, reason, primary, additional, load_error) = match result {
            Err(ContentError::ShaderWorkerCleanupUnconfirmed {
                asset,
                reason,
                cleanup,
                load_error,
            }) => (asset, reason, cleanup, Some(first.cleanup), load_error),
            Err(error) => (
                error.asset().to_owned(),
                format!(
                    "{error}. Speculative shader worker retirement was unconfirmed ({})",
                    first.reason
                ),
                first.cleanup,
                None,
                Some(Box::new(error)),
            ),
            Ok(_) => (first.asset, first.reason, first.cleanup, None, None),
        };
        let mut remaining = additional
            .into_iter()
            .chain(pending.map(|owner| owner.cleanup));
        let cleanup = match remaining.next() {
            None => primary,
            Some(next) => {
                let mut owners = vec![primary, next];
                owners.extend(remaining);
                Box::new(CleanupGroup(owners))
            }
        };
        Err(ContentError::ShaderWorkerCleanupUnconfirmed {
            asset,
            reason,
            cleanup,
            load_error,
        })
    }
}

impl ShaderCompileHost for PrefetchHost<'_> {
    fn transact(
        &self,
        request: &CompileRequest,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        let transact = || self.options.shader_host.transact(request, deadline, cancel);
        if matches!(request, CompileRequest::Compile { .. }) {
            return self.compile(request, deadline, cancel);
        }
        let key = serde_json::to_vec(request).ok();
        let mut memo = self.memo.lock().expect("shader prefetch memo poisoned");
        let Some(index) = key.and_then(|key| memo.keys.get(key.as_slice()).copied()) else {
            drop(memo);
            if matches!(request, CompileRequest::Compare(_)) {
                // An unplanned comparison still shares one answer per load.
                return self.compile(request, deadline, cancel);
            }
            load_trace::count(Phase::ShaderPrefetchMiss);
            return transact();
        };
        if matches!(memo.entries[index], Entry::Running) {
            let _trace = load_trace::span(Phase::ShaderPrefetchWait);
            memo = self
                .completed
                .wait_while(memo, |memo| matches!(memo.entries[index], Entry::Running))
                .expect("shader prefetch memo poisoned while waiting for a planned request");
        }
        match &memo.entries[index] {
            Entry::Queued(_) => {
                memo.entries[index] = Entry::Running;
                drop(memo);
                let result = transact();
                match &result {
                    Ok(response) => {
                        self.complete_response(index, serialized_response_len(response), || {
                            response.clone()
                        })
                    }
                    Err(_) => self.complete(index, Entry::DoneFailed),
                }
                result
            }
            Entry::DoneOk(response) => {
                let response = Arc::clone(response);
                drop(memo);
                if cancel() || Instant::now() >= deadline {
                    return transact();
                }
                load_trace::count(Phase::ShaderPrefetchHit);
                Ok((*response).clone())
            }
            Entry::DoneFailed => {
                drop(memo);
                transact()
            }
            Entry::Unconfirmed(_) => {
                let Entry::Unconfirmed(owner) =
                    std::mem::replace(&mut memo.entries[index], Entry::DoneFailed)
                else {
                    unreachable!("the locked entry is unconfirmed");
                };
                Err(ShaderHostError::CleanupUnconfirmed {
                    reason: owner.reason,
                    cleanup: owner.cleanup,
                })
            }
            Entry::Running => unreachable!("running entries are awaited"),
        }
    }
}

fn serialized_response_len(response: &CompileResponse) -> Option<usize> {
    struct ByteCount(usize);
    impl std::io::Write for ByteCount {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut count = ByteCount(0);
    serde_json::to_writer(&mut count, response).ok()?;
    Some(count.0)
}

#[derive(Debug)]
struct CleanupGroup(Vec<Box<dyn ShaderWorkerCleanup>>);

impl ShaderWorkerCleanup for CleanupGroup {
    fn retry_retire(&mut self, deadline: Instant) -> Result<(), CleanupError> {
        let mut failure = None;
        self.0
            .retain_mut(|owner| match owner.retry_retire(deadline) {
                Ok(()) => false,
                Err(error) => {
                    failure.get_or_insert(error);
                    true
                }
            });
        failure.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
#[path = "prefetch_tests.rs"]
mod tests;
