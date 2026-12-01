//! Opt-in bounded measurement; never changes decode admission or success.
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, time::Instant};

#[derive(Default)]
struct Span {
    calls: u64,
    ns: u128,
    cpu_ticks: u64,
}

pub struct Profile {
    enabled: bool,
    started: Instant,
    spans: BTreeMap<&'static str, Span>,
    loops: Vec<Value>,
    teardown: Value,
    first: Option<u128>,
    sixteenth: Option<u128>,
    last: Option<Value>,
    cpu_read_errors: u64,
}

impl Profile {
    pub fn new() -> Self {
        Self {
            enabled: std::env::var_os("WLR_VIDEO_CYCLE_PROFILE").is_some_and(|v| v == "1"),
            started: Instant::now(),
            spans: BTreeMap::new(),
            loops: Vec::new(),
            teardown: Value::Null,
            first: None,
            sixteenth: None,
            last: None,
            cpu_read_errors: 0,
        }
    }
    pub fn begin(&mut self) -> Option<(Instant, Option<u64>)> {
        self.enabled.then(|| (Instant::now(), self.cpu_ticks()))
    }
    fn cpu_ticks(&mut self) -> Option<u64> {
        let ticks = fs::read_to_string("/proc/thread-self/stat")
            .ok()
            .and_then(|s| {
                let fields: Vec<_> = s.rsplit_once(')')?.1.split_whitespace().collect();
                fields
                    .get(11)?
                    .parse::<u64>()
                    .ok()?
                    .checked_add(fields.get(12)?.parse::<u64>().ok()?)
            });
        if ticks.is_none() {
            self.cpu_read_errors += 1;
        }
        ticks
    }
    pub fn end(&mut self, name: &'static str, mark: Option<(Instant, Option<u64>)>) {
        if let Some((at, before)) = mark {
            let ns = at.elapsed().as_nanos();
            let after = self.cpu_ticks();
            let span = self.spans.entry(name).or_default();
            span.calls += 1;
            span.ns += ns;
            if let (Some(a), Some(b)) = (before, after) {
                span.cpu_ticks += b.saturating_sub(a);
            }
        }
    }
    pub fn frame(&mut self, cycle: usize, index: usize, source: i64) {
        if !self.enabled {
            return;
        }
        let at = self.started.elapsed().as_nanos();
        if index == 0 {
            self.first = Some(at);
        }
        if index == 15 {
            self.sixteenth = Some(at);
        }
        self.last = Some(json!({"cycle":cycle,"index":index,"source_pts_ns":source,"at_ns":at}));
    }
    pub fn finish_loop(&mut self, cycle: usize, eof: bool) {
        if !self.enabled {
            return;
        }
        let spans = self.take_spans();
        self.loops.push(json!({"cycle":cycle,"actual_eof":eof,"spans":spans,
            "first_frame_ns":self.first.take(),"sixteenth_frame_ns":self.sixteenth.take(),"last_frame":self.last.take()}));
    }
    pub fn finish_teardown(&mut self) {
        if self.enabled {
            self.teardown = json!({"spans":self.take_spans()});
        }
    }
    fn take_spans(&mut self) -> BTreeMap<&'static str, Value> {
        std::mem::take(&mut self.spans)
            .into_iter()
            .map(|(k, v)| {
                (
                    k,
                    json!({"calls":v.calls,"wall_ns":v.ns,"thread_cpu_ticks":v.cpu_ticks}),
                )
            })
            .collect()
    }
    pub fn value(&self) -> Value {
        if !self.enabled {
            return Value::Null;
        }
        json!({"proof_version":"b2-cycle-profile-v1","loops":self.loops,"teardown":self.teardown,"cpu_read_errors":self.cpu_read_errors,
            "cpu_units":"Linux USER_HZ raw ticks; coarse per-span sampling, not nanosecond CPU precision",
            "observer":"per-span /proc/thread-self/stat reads add overhead; end read excluded from wall_ns",
            "unresolved":["consumer poll dequeues/tracks completed frames; Pending includes worker/FFmpeg/transport/queue readiness",
                "pipe reads, metadata validation and next Vec allocation/zeroing run in decode worker; counted only in process-wide sampled helper CPU, not caller thread ticks",
                "FFmpeg CPU combines codec, SDR filter, rawvideo and framecrc checksum; no component split measured"]})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_second_cycle_keeps_first_cycle_and_last_observed_frame() {
        let mut profile = Profile::new();
        profile.enabled = true;
        let mark = profile.begin();
        profile.end("frame_poll", mark);
        profile.frame(0, 0, 0);
        profile.frame(0, 15, 250_000_000);
        profile.finish_loop(0, true);
        profile.frame(1, 250, 4_166_666_666);
        profile.finish_loop(1, false);
        let stop = profile.begin();
        profile.end("stop", stop);
        profile.finish_teardown();
        let value = profile.value();
        assert_eq!(value["loops"].as_array().expect("loop array").len(), 2);
        assert_eq!(value["teardown"]["spans"]["stop"]["calls"], 1);
        assert_eq!(value["loops"][0]["actual_eof"], true);
        assert_eq!(value["loops"][0]["spans"]["frame_poll"]["calls"], 1);
        assert_eq!(value["loops"][1]["actual_eof"], false);
        assert_eq!(value["loops"][1]["last_frame"]["index"], 250);
        assert_eq!(
            value["loops"][1]["last_frame"]["source_pts_ns"],
            4_166_666_666_i64
        );
    }
}
