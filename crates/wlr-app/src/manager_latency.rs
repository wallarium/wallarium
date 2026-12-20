//! Timing of a queued mutation and the workers it launches during dispatch.
//! All journal offsets are milliseconds from queue intake, with fractional
//! milliseconds preserved. Missing marks are serialized as null.
//! `outcome` describes the request and its workers. `code` carries the wire
//! error code for request failures. `reply` records whether the response was
//! sent or lost, or is null when dispatch attempted no reply.

use std::{
    cell::Cell,
    collections::VecDeque,
    time::{Duration, Instant},
};

use serde::Serialize;
use wlr_control::protocol::ErrorCode;

use super::Worker;

const WAIT: Duration = Duration::from_secs(60);
const MAX_PARKED: usize = 16;

#[derive(Clone, Default)]
pub(super) struct Clock {
    #[cfg(test)]
    manual: Option<std::sync::Arc<std::sync::Mutex<Instant>>>,
}

impl Clock {
    fn at(&self, real: Instant) -> Instant {
        #[cfg(test)]
        if let Some(manual) = &self.manual {
            return *manual.lock().expect("latency clock advance panicked");
        }
        real
    }

    pub(super) fn now(&self) -> Instant {
        self.at(Instant::now())
    }

    /// Latency and admission share the production stamp. In tests only the
    /// latency stamp can move with the manual clock; queue expiry stays real.
    pub(super) fn queue_stamps(&self) -> (Instant, Instant) {
        let real = Instant::now();
        (self.at(real), real)
    }

    #[cfg(test)]
    pub(super) fn manual() -> Self {
        Self {
            manual: Some(std::sync::Arc::new(std::sync::Mutex::new(Instant::now()))),
        }
    }

    #[cfg(test)]
    pub(super) fn advance(&self, delay: Duration) {
        if let Some(manual) = &self.manual {
            *manual.lock().expect("latency clock advance panicked") += delay;
        }
    }
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct TestDelays {
    pub(super) persist: Duration,
    pub(super) after_intent_saved: Option<Box<dyn FnOnce() + Send>>,
    pub(super) pointer_analysis: Duration,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct TestCounts {
    pub(super) pointer_analyses: Cell<usize>,
    pub(super) status_builds: Cell<usize>,
}

/// Shared by the original connection and any deferred property reply.
pub(super) struct ExchangeMarks {
    clock: Clock,
    accepted: Cell<Option<(u64, Instant)>>,
    reply: Cell<Option<ReplyDelivery>>,
}

impl ExchangeMarks {
    pub(super) fn new(clock: Clock) -> Self {
        Self {
            clock,
            accepted: Cell::new(None),
            reply: Cell::new(None),
        }
    }

    pub(super) fn accept(&self, revision: u64) {
        if self.accepted.get().is_none() {
            self.accepted.set(Some((revision, self.clock.now())));
        }
    }

    pub(super) fn reply(&self, delivery: ReplyDelivery) {
        // Preserve a failed offer write even if a later error frame is sent.
        if self.reply.get().is_none() {
            self.reply.set(Some(delivery));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Outcome {
    Ok,
    Error,
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum ReplyDelivery {
    Sent,
    Lost,
}

#[derive(Debug, Serialize)]
pub(super) struct Record {
    pub(super) request_id: u64,
    pub(super) kind: &'static str,
    pub(super) revision: Option<u64>,
    pub(super) received_ms: u64,
    pub(super) dequeued: f64,
    pub(super) accepted: Option<f64>,
    pub(super) intent_saved: Option<f64>,
    pub(super) received_to_spawn_ms: Option<f64>,
    pub(super) workers: Vec<WorkerRecord>,
    pub(super) outcome: Outcome,
    pub(super) code: Option<ErrorCode>,
    pub(super) reply: Option<ReplyDelivery>,
}

#[derive(Debug, Serialize)]
pub(super) struct WorkerRecord {
    pub(super) output: String,
    pub(super) pid: u32,
    pub(super) request: u64,
    pub(super) origin: Origin,
    pub(super) spawn_enter: f64,
    pub(super) spawn_return: f64,
    pub(super) hello: Option<f64>,
    pub(super) ready: Option<f64>,
    pub(super) first_present: Option<f64>,
    #[serde(skip)]
    terminated: bool,
}

impl WorkerRecord {
    fn pending(&self) -> bool {
        self.first_present.is_none() && !self.terminated
    }
}

/// Where a launch's process came from: started for it, the adopted spare or
/// the parked process that showed it before (decision
/// `manager/output-change-parked-processes`). An adopted process's
/// `spawn_enter`, `spawn_return` and `hello` all mark its adoption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Origin {
    Launch,
    Spare,
    Parked,
}

#[derive(Clone, Copy)]
pub(super) enum Mark {
    Hello,
    Ready,
    FirstPresent,
}

pub(super) struct Trace {
    received: Instant,
    record: Record,
}

impl Trace {
    pub(super) fn new(
        request_id: u64,
        kind: &'static str,
        since: Instant,
        dequeued: Instant,
    ) -> Self {
        Self {
            received: since,
            record: Record {
                request_id,
                kind,
                revision: None,
                received_ms: 0,
                dequeued: offset_ms(since, dequeued),
                accepted: None,
                intent_saved: None,
                received_to_spawn_ms: None,
                workers: Vec::new(),
                outcome: Outcome::Ok,
                code: None,
                reply: None,
            },
        }
    }

    pub(super) fn exchange(&mut self, marks: ExchangeMarks) {
        if let Some((revision, at)) = marks.accepted.into_inner() {
            self.record.accepted = Some(offset_ms(self.received, at));
            self.record.revision = Some(revision);
        }
        self.record.reply = marks.reply.into_inner();
    }

    pub(super) fn request_failed(&mut self, code: ErrorCode) {
        self.record.outcome = Outcome::Error;
        self.record.code = Some(code);
    }

    fn due(&self) -> Instant {
        self.received + WAIT
    }

    fn pending(&self) -> bool {
        self.record.workers.iter().any(WorkerRecord::pending)
    }

    fn observe_terminations(&mut self, worker_alive: &impl Fn(u64, u32) -> bool) {
        for worker in &mut self.record.workers {
            if worker.pending() && !worker_alive(worker.request, worker.pid) {
                worker.terminated = true;
                self.record.outcome = Outcome::Error;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Tracker {
    pub(super) clock: Clock,
    pub(super) executing: Option<Trace>,
    parked: VecDeque<Trace>,
    #[cfg(test)]
    pub(super) emitted: Vec<Record>,
}

impl Tracker {
    pub(super) fn intent_saved(&mut self, revision: u64) {
        if let Some(trace) = &mut self.executing
            && trace.record.intent_saved.is_none()
        {
            trace.record.intent_saved = Some(offset_ms(trace.received, self.clock.now()));
            trace.record.revision = Some(revision);
        }
    }

    pub(super) fn spawn_enter(&self) -> Option<Instant> {
        self.executing.as_ref().map(|_| self.clock.now())
    }

    pub(super) fn spawn_return(
        &mut self,
        entered: Instant,
        output: &str,
        request: u64,
        pid: Option<u32>,
        origin: Origin,
    ) {
        let Some(trace) = &mut self.executing else {
            return;
        };
        let Some(pid) = pid else {
            trace.record.outcome = Outcome::Error;
            return;
        };
        let spawn_return = offset_ms(trace.received, self.clock.now());
        let spawn_enter = offset_ms(trace.received, entered);
        trace.record.received_to_spawn_ms.get_or_insert(spawn_enter);
        trace.record.workers.push(WorkerRecord {
            output: output.to_owned(),
            pid,
            request,
            origin,
            spawn_enter,
            spawn_return,
            hello: None,
            ready: None,
            first_present: None,
            terminated: false,
        });
    }

    pub(super) fn mark(&mut self, worker: &Worker, mark: Mark) {
        self.mark_process(worker.ticket.request, worker.owned.id(), mark);
    }

    pub(super) fn mark_process(&mut self, request: u64, pid: u32, mark: Mark) {
        let entry = self
            .executing
            .iter_mut()
            .chain(&mut self.parked)
            .find_map(|trace| {
                trace
                    .record
                    .workers
                    .iter_mut()
                    .find(|worker| {
                        worker.request == request && worker.pid == pid && worker.pending()
                    })
                    .map(|worker| (trace.received, worker))
            });
        if let Some((received, worker)) = entry {
            let at = self.clock.now();
            if !matches!(mark, Mark::Hello) && at >= received + WAIT {
                return;
            }
            let slot = match mark {
                Mark::Hello => &mut worker.hello,
                Mark::Ready => &mut worker.ready,
                Mark::FirstPresent => &mut worker.first_present,
            };
            slot.get_or_insert_with(|| offset_ms(received, at));
        }
    }

    pub(super) fn finish(&mut self, trace: Trace) {
        if !trace.record.workers.is_empty() && self.clock.now() >= trace.due() {
            self.timeout(trace);
        } else if trace.pending() {
            if self.parked.len() == MAX_PARKED
                && let Some(oldest) = self.parked.pop_front()
            {
                self.timeout(oldest);
            }
            self.parked.push_back(trace);
        } else {
            self.emit(trace.record);
        }
    }

    pub(super) fn refresh(&mut self, worker_alive: impl Fn(u64, u32) -> bool) {
        if let Some(executing) = &mut self.executing {
            executing.observe_terminations(&worker_alive);
        }
        if self.parked.is_empty() {
            return;
        }
        let now = self.clock.now();
        for _ in 0..self.parked.len() {
            let Some(mut trace) = self.parked.pop_front() else {
                break;
            };
            if trace.pending() && now >= trace.due() {
                self.timeout(trace);
                continue;
            }
            trace.observe_terminations(&worker_alive);
            if trace.pending() {
                self.parked.push_back(trace);
            } else {
                self.emit(trace.record);
            }
        }
    }

    pub(super) fn next_poll(&self, now: Instant) -> Option<Instant> {
        let due = self.parked.iter().map(Trace::due).min()?;
        Some(now + due.saturating_duration_since(self.clock.at(now)))
    }

    fn timeout(&mut self, mut trace: Trace) {
        trace.record.outcome = Outcome::Timeout;
        trace.record.code = None;
        self.emit(trace.record);
    }

    fn emit(&mut self, record: Record) {
        let json = serde_json::to_string(&record).expect("latency marks are finite JSON values");
        eprintln!("manager-latency {json}");
        #[cfg(test)]
        self.emitted.push(record);
    }
}

fn offset_ms(since: Instant, at: Instant) -> f64 {
    at.saturating_duration_since(since).as_secs_f64() * 1000.0
}
