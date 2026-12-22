//! Pipelines of one renderer candidate, compiled on helper threads while the
//! calling thread prepares the candidate's other resources.
//!
//! The driver compiles a pipeline for tens of milliseconds on one core and
//! compiles several at once, so [`scope`] costs about the slowest pipeline
//! instead of their sum. Which error refuses a candidate does not depend on the
//! threads: the one of its preparation, which made what the pipelines are built
//! from, otherwise the one of the first failed pipeline in request order.

use std::{
    cell::Cell,
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread::{self, Scope},
};

use wlr_cpu::WorkerSet;

use crate::{Gpu, RenderError, preparation};

/// Threads compiling the pipelines of one candidate, the calling one included.
const MAX_THREADS: usize = 5;

/// A pipeline requested from [`Builds`]; built when the [`scope`] returns `Ok`.
#[derive(Clone, Debug)]
pub(crate) struct BuiltPipeline(Arc<OnceLock<wgpu::RenderPipeline>>);

impl BuiltPipeline {
    pub(crate) fn get(&self) -> &wgpu::RenderPipeline {
        self.0
            .get()
            .expect("a candidate leaves its scope only with every pipeline built")
    }
}

impl From<wgpu::RenderPipeline> for BuiltPipeline {
    fn from(pipeline: wgpu::RenderPipeline) -> Self {
        Self(Arc::new(OnceLock::from(pipeline)))
    }
}

type Build = Box<dyn FnOnce(&Gpu) -> wgpu::RenderPipeline + Send>;

struct Job {
    /// Position among the requests of the scope.
    order: usize,
    /// The preparation stage an error of this pipeline is reported under.
    stage: &'static str,
    build: Build,
    built: BuiltPipeline,
}

/// What the compiling threads share.
struct Queue<'a> {
    gpu: &'a Gpu,
    jobs: Mutex<mpsc::Receiver<Job>>,
    /// The failure of the earliest request that failed so far.
    failure: Mutex<Option<(usize, RenderError)>>,
}

impl Queue<'_> {
    /// The next request; `None` when no more can come.
    fn next(&self) -> Option<Job> {
        // The guard is dropped before the build. A thread waiting here for a
        // request keeps the others waiting for the lock, which is the same.
        self.jobs
            .lock()
            .expect("no code panics while it holds the pipeline queue")
            .recv()
            .ok()
    }

    /// Builds requested pipelines until no more can be requested.
    fn run(&self) {
        while let Some(job) = self.next() {
            if self.failed_before(job.order) {
                continue;
            }
            // Error scopes belong to a thread: the job opens and drains its own.
            match preparation::checked(self.gpu, job.stage, || Ok((job.build)(self.gpu))) {
                Ok(pipeline) => job
                    .built
                    .0
                    .set(pipeline)
                    .expect("a request is built only once"),
                Err(error) => self.fail(job.order, error),
            }
        }
    }

    /// Whether the candidate is already refused by a request before `order`.
    fn failed_before(&self, order: usize) -> bool {
        self.failure
            .lock()
            .expect("no code panics while it holds the pipeline failure")
            .as_ref()
            .is_some_and(|(failed, _)| *failed < order)
    }

    fn fail(&self, order: usize, error: RenderError) {
        let mut failure = self
            .failure
            .lock()
            .expect("no code panics while it holds the pipeline failure");
        if failure.as_ref().is_none_or(|(failed, _)| order < *failed) {
            *failure = Some((order, error));
        }
    }
}

/// Takes the pipeline requests of one candidate.
pub(crate) struct Builds<'scope, 'env> {
    scope: &'scope Scope<'scope, 'env>,
    queue: &'env Queue<'env>,
    workers: &'env WorkerSet,
    jobs: mpsc::Sender<Job>,
    requested: Cell<usize>,
}

impl Builds<'_, '_> {
    /// Requests the pipeline `build` creates; its GPU errors refuse the candidate
    /// as errors of `stage`.
    pub(crate) fn request(
        &self,
        stage: &'static str,
        build: impl FnOnce(&Gpu) -> wgpu::RenderPipeline + Send + 'static,
    ) -> BuiltPipeline {
        let order = self.requested.replace(self.requested.get() + 1);
        // One helper per request up to the limit; the calling thread is the last
        // worker of the set.
        if order + 1 < self.workers.threads {
            let (queue, workers) = (self.queue, self.workers);
            let helper = thread::Builder::new()
                .name("pipeline-build".into())
                .spawn_scoped(self.scope, move || {
                    workers.pin_current_thread();
                    queue.run();
                });
            // Without a helper the pipelines are left to the other threads.
            drop(helper);
        }
        let built = BuiltPipeline(Arc::default());
        self.jobs
            .send(Job {
                order,
                stage,
                build: Box::new(build),
                built: built.clone(),
            })
            .expect("the queue outlives the scope");
        built
    }
}

/// Runs `prepare` and returns its candidate once every pipeline it requested is
/// built. The calling thread helps after `prepare`. A panic of a build is a panic
/// here, after the other threads ended.
///
/// `prepare` drains the error scopes of what it makes before it returns
/// ([`preparation::checked`] inside, not around): a pipeline of a refused layout
/// or module fails too, and only the error of `prepare` names the cause.
///
/// # Errors
/// The error of `prepare`, and then pipelines not begun yet are not built;
/// otherwise the error of the earliest failed pipeline.
pub(crate) fn scope<T>(
    gpu: &Gpu,
    prepare: impl FnOnce(&Builds<'_, '_>) -> Result<T, RenderError>,
) -> Result<T, RenderError> {
    scope_on(gpu, &wlr_cpu::worker_set(MAX_THREADS), prepare)
}

fn scope_on<T>(
    gpu: &Gpu,
    workers: &WorkerSet,
    prepare: impl FnOnce(&Builds<'_, '_>) -> Result<T, RenderError>,
) -> Result<T, RenderError> {
    let (jobs, requests) = mpsc::channel();
    let queue = Queue {
        gpu,
        jobs: Mutex::new(requests),
        failure: Mutex::default(),
    };
    let candidate = thread::scope(|scope| {
        let builds = Builds {
            scope,
            queue: &queue,
            workers,
            jobs,
            requested: Cell::new(0),
        };
        let candidate = prepare(&builds);
        // Ends the queue: the threads leave it when the last job is taken.
        drop(builds);
        if candidate.is_ok() {
            queue.run();
        } else {
            while queue.next().is_some() {}
        }
        candidate
    });
    let candidate = candidate?;
    let failure = queue
        .failure
        .into_inner()
        .expect("no code panics while it holds the pipeline failure");
    match failure {
        Some((_, error)) => Err(error),
        None => Ok(candidate),
    }
}

#[cfg(test)]
#[path = "pipeline_builds_tests.rs"]
mod tests;
