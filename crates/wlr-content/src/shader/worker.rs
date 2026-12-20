//! Host boundary for untrusted shader compilation.
//!
//! Content owns the request/response protocol, the per-program deadline policy
//! and the pure compiler step ([`serve`]). Running that step in isolation
//! (child processes, resource limits, IPC, retirement) belongs to the host,
//! which injects it through [`ShaderCompileHost`].

use std::time::{Duration, Instant};

use super::model::{
    Comparison, CompileRequest, CompileResponse, CompiledProgram, CompilerRoute, PipelineInput,
    SamplerPolicy, SourceProgram,
};
use crate::{ContentError, SceneLoadOptions, invalid};

/// Wall-clock budget of one compile phase (prepare or compile) of one program.
pub const PROGRAM_SECONDS: u64 = 10;
const LOAD_SECONDS: u64 = 30;

/// Largest JSON payload of one worker message, request or response.
pub const IPC_FRAME_BYTES: usize = 8 << 20;

/// The pure compiler step. The host calls it inside its isolated worker, after
/// limits are applied and before any response is written.
#[must_use]
pub fn serve(request: CompileRequest) -> CompileResponse {
    match request {
        CompileRequest::Prepare(source) => {
            CompileResponse::Prepared(super::frontend::prepare(&source))
        }
        CompileRequest::Compile { pipeline, policies } => {
            CompileResponse::Compiled(super::compiler::compile_with_sampling(&pipeline, &policies))
        }
        CompileRequest::Compare(programs) => CompileResponse::Compared(
            super::equivalence::compare(&programs.supplied, &programs.reference),
        ),
    }
}

/// Decodes the answer to `request` from the JSON the worker writes. Every
/// answer a host returns passes here, from the worker or from a store of
/// earlier answers: the size cap, the encoding and the phase are checked once.
///
/// # Errors
/// The reason the bytes are not an answer to `request`.
pub fn decode_response(request: &CompileRequest, bytes: &[u8]) -> Result<CompileResponse, String> {
    if bytes.len() > IPC_FRAME_BYTES {
        return Err(format!(
            "shader response of {} bytes exceeds 8 MiB",
            bytes.len()
        ));
    }
    let response =
        serde_json::from_slice(bytes).map_err(|value| format!("shader response JSON: {value}"))?;
    match (request, &response) {
        (CompileRequest::Prepare(_), CompileResponse::Prepared(_))
        | (CompileRequest::Compile { .. }, CompileResponse::Compiled(_))
        | (CompileRequest::Compare(_), CompileResponse::Compared(_)) => Ok(response),
        (CompileRequest::Prepare(_), _) => {
            Err("shader response phase mismatch: expected prepare".into())
        }
        (CompileRequest::Compile { .. }, _) => {
            Err("shader response phase mismatch: expected compile".into())
        }
        (CompileRequest::Compare(_), _) => {
            Err("shader response phase mismatch: expected compare".into())
        }
    }
}

/// Executes one compile request under the host's isolation.
///
/// Implementations: the host's isolated worker launcher; tests may substitute
/// an in-process or refusing host. Content leaves process supervision to the
/// host. Scene preparation can call the same host concurrently.
pub trait ShaderCompileHost {
    /// Runs `request` and returns its response, or fails without a response.
    ///
    /// `deadline` and `cancel` bound admission and the workload. A response
    /// or ordinary error guarantees that no process is still executing this
    /// request. Pooled processes can remain available for reuse until the host
    /// retires them at the end of scene preparation.
    ///
    /// # Errors
    /// [`ShaderHostError::Failed`] for ordinary failures (timeout, cancellation,
    /// crash, protocol); [`ShaderHostError::Unsupported`] when isolation is not
    /// available on this platform; [`ShaderHostError::CleanupUnconfirmed`] when the host
    /// could not confirm that the work stopped and retains its owner.
    fn transact(
        &self,
        request: &CompileRequest,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError>;
}

/// Failure of one host compile transaction.
#[derive(Debug)]
pub enum ShaderHostError {
    /// No response; the host confirmed nothing from this request still runs.
    Failed(String),
    /// The host has no isolated compiler on this platform; nothing was started.
    Unsupported(String),
    /// Retirement of the isolated work is unconfirmed; `cleanup` owns it.
    CleanupUnconfirmed {
        reason: String,
        cleanup: Box<dyn ShaderWorkerCleanup>,
    },
}

/// Host-owned isolated work whose retirement is not yet confirmed.
///
/// The owner must be retained (never dropped as a way to "finish") until
/// [`retry_retire`](Self::retry_retire) succeeds.
pub trait ShaderWorkerCleanup: Send + Sync + std::fmt::Debug {
    /// Retries retirement within `deadline` and an implementation bound.
    ///
    /// # Errors
    /// Retirement is still unconfirmed; ownership remains with this guard.
    fn retry_retire(&mut self, deadline: Instant) -> Result<(), CleanupError>;
}

/// A failed bounded retirement attempt; ownership remains with the guard.
#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
pub struct CleanupError {
    pub reason: String,
}

/// Prepared active resources plus the original, non-resettable program deadline.
pub(crate) struct PreparedProgram {
    pipeline: PipelineInput,
    deadline: Instant,
}

impl PreparedProgram {
    pub(crate) fn pipeline(&self) -> &PipelineInput {
        &self.pipeline
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }
}

pub(crate) fn prepare_owned(
    source: SourceProgram,
    options: &SceneLoadOptions<'_>,
) -> Result<PreparedProgram, ContentError> {
    let start = Instant::now();
    let _trace = crate::load_trace::span(crate::load_trace::Phase::ShaderPrepare);
    let deadline = options
        .deadline
        .min(start + Duration::from_secs(LOAD_SECONDS))
        .min(start + Duration::from_secs(PROGRAM_SECONDS));
    let asset = source.label.clone();
    let request = CompileRequest::Prepare(source);
    prepared_response(
        transact(&request, &asset, deadline, options)?,
        &asset,
        deadline,
    )
}

fn prepared_response(
    response: CompileResponse,
    asset: &str,
    deadline: Instant,
) -> Result<PreparedProgram, ContentError> {
    match response {
        CompileResponse::Prepared(result) => Ok(PreparedProgram {
            pipeline: result.map_err(|value| crate::unsupported(asset, value.to_string()))?,
            deadline,
        }),
        _ => Err(invalid(
            asset,
            "shader response phase mismatch: expected prepare",
        )),
    }
}

pub(crate) fn compile_prepared_owned(
    prepared: PreparedProgram,
    policies: Vec<SamplerPolicy>,
    options: &SceneLoadOptions<'_>,
) -> Result<(PipelineInput, CompiledProgram), ContentError> {
    let _trace = crate::load_trace::span(crate::load_trace::Phase::ShaderCompile);
    let PreparedProgram { pipeline, deadline } = prepared;
    let asset = pipeline.label.clone();
    let request = CompileRequest::Compile { pipeline, policies };
    let response = transact(&request, &asset, deadline, options)?;
    let program = compiled_response(response, &asset)?;
    if program.route != CompilerRoute::NagaGlsl {
        return Err(invalid(&asset, "shader response used an unadmitted route"));
    }
    // The host borrows the request. Recover the exact prepared pipeline after
    // the independently retired compile transaction; no pipeline clone is needed.
    let CompileRequest::Compile { pipeline, .. } = request else {
        unreachable!("locally constructed compile request")
    };
    Ok((pipeline, program))
}

fn compiled_response(
    response: CompileResponse,
    asset: &str,
) -> Result<CompiledProgram, ContentError> {
    match response {
        CompileResponse::Compiled(result) => {
            result.map_err(|value| crate::unsupported(asset, value.to_string()))
        }
        _ => Err(invalid(
            asset,
            "shader response phase mismatch: expected compile",
        )),
    }
}

/// Compares two programs in the isolated compiler. The inner error is the
/// difference; the outer one is a failed transaction.
pub(crate) fn compare_owned(
    supplied: SourceProgram,
    reference: SourceProgram,
    options: &SceneLoadOptions<'_>,
) -> Result<Result<(), super::model::SpikeError>, ContentError> {
    let _trace = crate::load_trace::span(crate::load_trace::Phase::ShaderPrepare);
    let deadline = Instant::now() + Duration::from_secs(PROGRAM_SECONDS);
    let asset = supplied.label.clone();
    let request = CompileRequest::Compare(Box::new(Comparison {
        supplied,
        reference,
    }));
    match transact(&request, &asset, deadline, options)? {
        CompileResponse::Compared(result) => Ok(result),
        _ => Err(invalid(
            &asset,
            "shader response phase mismatch: expected compare",
        )),
    }
}

fn transact(
    request: &CompileRequest,
    asset: &str,
    deadline: Instant,
    options: &SceneLoadOptions<'_>,
) -> Result<CompileResponse, ContentError> {
    let end = deadline.min(options.deadline);
    // Refuse before the host admits any work; the host re-checks both itself.
    if (options.cancel)() {
        return Err(invalid(asset, "worker: cancelled: host requested stop"));
    }
    if Instant::now() >= end {
        return Err(invalid(
            asset,
            "worker: program_timeout: host/program deadline",
        ));
    }
    match options.shader_host.transact(request, end, options.cancel) {
        Ok(response) => Ok(response),
        Err(ShaderHostError::Failed(reason)) => Err(invalid(asset, reason)),
        Err(ShaderHostError::Unsupported(feature)) => Err(crate::unsupported(asset, feature)),
        Err(ShaderHostError::CleanupUnconfirmed { reason, cleanup }) => {
            Err(ContentError::ShaderWorkerCleanupUnconfirmed {
                asset: asset.to_owned(),
                reason,
                cleanup,
                load_error: None,
            })
        }
    }
}

/// Unit-test host for paths that must never reach shader compilation.
#[cfg(test)]
pub(crate) struct NoCompileHost;

#[cfg(test)]
impl ShaderCompileHost for NoCompileHost {
    fn transact(
        &self,
        _: &CompileRequest,
        _: Instant,
        _: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        panic!("this test path must not reach shader compilation")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::shader::model::SpikeError;

    fn error(feature: &str, detail: &str) -> SpikeError {
        SpikeError::new("worker", feature, detail)
    }

    #[test]
    fn phase_failures_cannot_be_mistaken_for_prepared_or_compiled_success() {
        let deadline = Instant::now();
        let failure = prepared_response(
            CompileResponse::Prepared(Err(error("fixture_prepare", "refused"))),
            "fixture",
            deadline,
        )
        .err()
        .expect("prepare failure must not yield an owned prepared token");
        assert!(failure.to_string().contains("fixture_prepare"));
        let mismatch = prepared_response(
            CompileResponse::Compiled(Err(error("fixture_compile", "refused"))),
            "fixture",
            deadline,
        )
        .err()
        .expect("compile response is not prepare success");
        assert!(mismatch.to_string().contains("phase mismatch"));
        let mismatch = compiled_response(
            CompileResponse::Prepared(Err(error("fixture_prepare", "refused"))),
            "fixture",
        )
        .unwrap_err();
        assert!(mismatch.to_string().contains("phase mismatch"));
    }

    #[test]
    fn decoded_response_must_answer_the_phase_of_its_request() {
        let compile = CompileRequest::Compile {
            pipeline: empty_pipeline(),
            policies: Vec::new(),
        };
        let compared = serde_json::to_vec(&CompileResponse::Compared(Err(error(
            "fixture_compare",
            "different",
        ))))
        .unwrap();
        let mismatch = decode_response(&compile, &compared).unwrap_err();
        assert_eq!(mismatch, "shader response phase mismatch: expected compile");

        let compiled =
            serde_json::to_vec(&CompileResponse::Compiled(Err(error("fixture", "refused"))))
                .unwrap();
        let Ok(CompileResponse::Compiled(Err(refusal))) = decode_response(&compile, &compiled)
        else {
            panic!("a refusal inside the answer is still an answer of its phase")
        };
        assert!(refusal.to_string().contains("refused"));
    }

    #[test]
    fn decoded_response_refuses_garbage_and_oversized_bytes() {
        let compile = CompileRequest::Compile {
            pipeline: empty_pipeline(),
            policies: Vec::new(),
        };
        let garbage = decode_response(&compile, b"{\"Compiled\":").unwrap_err();
        assert!(garbage.starts_with("shader response JSON:"), "{garbage}");
        let oversized = vec![b' '; IPC_FRAME_BYTES + 1];
        let refusal = decode_response(&compile, &oversized).unwrap_err();
        assert!(refusal.contains("exceeds 8 MiB"), "{refusal}");
    }

    #[test]
    fn host_gap_cancellation_prevents_compile_child_spawn() {
        let options = SceneLoadOptions {
            shader_host: &NoCompileHost,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &|| true,
        };
        let failure = transact(
            &CompileRequest::Compile {
                pipeline: empty_pipeline(),
                policies: Vec::new(),
            },
            "fixture",
            options.deadline,
            &options,
        )
        .unwrap_err();
        assert!(failure.to_string().contains("cancelled"));
    }

    fn empty_pipeline() -> PipelineInput {
        PipelineInput {
            label: "deadline fixture".into(),
            vertex: String::new(),
            fragment: String::new(),
            attributes: Vec::new(),
            varyings: Vec::new(),
            uniform_blocks: Vec::new(),
            samplers: Vec::new(),
            closure: Vec::new(),
            combos: Default::default(),
            discovered_combos: Default::default(),
            source_sha256: String::new(),
        }
    }

    #[test]
    fn prepared_deadline_cannot_be_reset_by_fresh_host_options() {
        let deadline = Instant::now() - Duration::from_millis(1);
        let prepared = PreparedProgram {
            pipeline: empty_pipeline(),
            deadline,
        };
        assert_eq!(prepared.deadline(), deadline);
        assert_eq!(prepared.pipeline().label, "deadline fixture");
        let options = SceneLoadOptions {
            // The host panics if the inherited deadline check were accidentally
            // replaced by a fresh phase budget.
            shader_host: &NoCompileHost,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &|| false,
        };
        let failure = compile_prepared_owned(prepared, Vec::new(), &options).unwrap_err();
        assert!(failure.to_string().contains("program_timeout"));
    }

    /// Records the bounds it receives and answers with a fixed result.
    struct Scripted {
        result: fn() -> Result<CompileResponse, ShaderHostError>,
        seen_deadline: std::sync::Mutex<Option<Instant>>,
    }
    impl ShaderCompileHost for Scripted {
        fn transact(
            &self,
            _: &CompileRequest,
            deadline: Instant,
            _: &dyn Fn() -> bool,
        ) -> Result<CompileResponse, ShaderHostError> {
            *self.seen_deadline.lock().expect("test mutex") = Some(deadline);
            (self.result)()
        }
    }

    #[derive(Debug)]
    struct Retained(&'static AtomicBool);
    impl ShaderWorkerCleanup for Retained {
        fn retry_retire(&mut self, _: Instant) -> Result<(), CleanupError> {
            self.0.store(true, Ordering::SeqCst);
            Ok(())
        }
    }
    static RETRIED: AtomicBool = AtomicBool::new(false);

    #[test]
    fn host_failures_map_to_material_errors_and_retain_cleanup_owner() {
        let host = Scripted {
            result: || Err(ShaderHostError::Failed("worker: spawn: refused".into())),
            seen_deadline: Default::default(),
        };
        let program_deadline = Instant::now() + Duration::from_secs(5);
        let options = SceneLoadOptions {
            shader_host: &host,
            deadline: Instant::now() + Duration::from_secs(30),
            cancel: &|| false,
        };
        let request = CompileRequest::Compile {
            pipeline: empty_pipeline(),
            policies: Vec::new(),
        };
        let failure = transact(&request, "fixture", program_deadline, &options).unwrap_err();
        assert!(
            matches!(&failure, ContentError::Invalid { asset, reason } if asset == "fixture" && reason.contains("spawn"))
        );
        // The host receives the stricter of the program and load deadlines.
        assert_eq!(
            *host.seen_deadline.lock().expect("test mutex"),
            Some(program_deadline)
        );
        let host = Scripted {
            result: || {
                Err(ShaderHostError::CleanupUnconfirmed {
                    reason: "direct child not reaped".into(),
                    cleanup: Box::new(Retained(&RETRIED)),
                })
            },
            seen_deadline: Default::default(),
        };
        let options = SceneLoadOptions {
            shader_host: &host,
            ..options
        };
        let ContentError::ShaderWorkerCleanupUnconfirmed {
            asset,
            reason,
            mut cleanup,
            ..
        } = transact(&request, "fixture", program_deadline, &options).unwrap_err()
        else {
            panic!("unconfirmed cleanup must keep its owner")
        };
        assert_eq!(
            (asset.as_str(), reason.as_str()),
            ("fixture", "direct child not reaped")
        );
        cleanup.retry_retire(Instant::now()).unwrap();
        assert!(RETRIED.load(Ordering::SeqCst));
    }
}
