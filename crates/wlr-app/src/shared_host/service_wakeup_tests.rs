//! The platform loops of two outputs on model time, over the real source: who
//! wakes for a routine service, and whether that wake finds one to do.
use super::*;
use crate::shared_host::output::member_service_deadline;

/// Time a frame holds the source.
const WORK: Duration = Duration::from_micros(300);
/// The largest delay between the time a loop asked for and its iteration.
const LATENESS: Duration = Duration::from_micros(200);

/// One output that presents at the vblanks nearest after a 60 FPS cap.
struct Output {
    vblank: Duration,
    /// When its vblank 0 falls.
    phase: Duration,
    /// Frames presented.
    frames: u32,
    /// The frame callback the loop still waits for.
    callback: Option<Instant>,
    wake: Instant,
    /// The wake is for the routine service, nothing of this output is due.
    for_service: bool,
    /// Composed the current production already.
    composed: bool,
}

impl Output {
    fn new(hz: u32, phase: Duration, start: Instant) -> Self {
        Self {
            vblank: Duration::from_secs(1) / hz,
            phase,
            frames: 0,
            callback: None,
            wake: start + phase,
            for_service: false,
            composed: false,
        }
    }

    fn next_frame(&self, start: Instant) -> Instant {
        let slot = f64::from(self.frames) / 60.0 / self.vblank.as_secs_f64();
        // Whole slots stay whole despite the rounded period.
        start + self.phase + self.vblank * (slot - 1e-6).ceil() as u32
    }
}

#[derive(Debug, Default)]
struct Wakeups {
    frames: u32,
    /// Services done by a frame.
    in_frames: u32,
    /// Wakes for the routine service that did it.
    serviced: u32,
    /// Wakes for a service another output's frame had done meanwhile.
    idle: u32,
}

/// Runs outputs of 120 and 144 Hz capped at 60, the second one `phase` later,
/// and counts the wakeups of `window` after `warmup`.
fn run(core: &mut SourceCore, phase: Duration, warmup: Duration, window: Duration) -> Wakeups {
    let start = core.service.next().expect("running");
    let mut outputs = [
        Output::new(120, Duration::ZERO, start),
        Output::new(144, phase, start),
    ];
    for index in 0..outputs.len() {
        let slot = core.slot(index);
        slot.attached = true;
        slot.active = true;
    }
    core.sync_pause(start).unwrap();
    let mut wakeups = Wakeups::default();
    let mut produced: Option<Instant> = None;
    let mut lateness = 0_u32;
    loop {
        let index = usize::from(outputs[1].wake < outputs[0].wake);
        // A fixed sequence: every run sees the same delays.
        lateness = lateness.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let now =
            outputs[index].wake + LATENESS.mul_f64(f64::from(lateness >> 8) / f64::from(1 << 24));
        if now >= start + warmup + window {
            return wakeups;
        }
        let counted = now >= start + warmup;
        // `SharedOutputPresenter::update`.
        core.refresh_owner();
        let updated = core
            .service_due(now)
            .then(|| core.service(now, None, index).unwrap().expect("a producer"));
        let output = &mut outputs[index];
        if output.for_service && counted {
            if updated.is_some() {
                wakeups.serviced += 1;
            } else {
                wakeups.idle += 1;
            }
        }
        output.callback = output.callback.filter(|at| *at > now);
        let mut end = now;
        // `SharedOutputPresenter::present`.
        if now >= output.next_frame(start) {
            end += WORK;
            output.frames += 1;
            output.callback = Some(now + output.vblank);
            wakeups.frames += u32::from(counted);
            let reuse = produced.is_some_and(|at| {
                let fastest = core.interval(0).min(core.interval(1));
                reuse_publication(now - at, Some(fastest), output.composed, false)
            });
            if !reuse {
                let time = core
                    .frame_time_after_acquire(now, None, index, updated)
                    .unwrap();
                if core
                    .service_before_frame(time, core.interval(index), index, updated)
                    .unwrap()
                {
                    wakeups.in_frames += u32::from(counted);
                    core.service.reanchor(end);
                    core.publish_service();
                }
                produced = Some(end);
                for output in &mut outputs {
                    output.composed = false;
                }
            }
            outputs[index].composed = true;
            core.slot(index).cadence.presented(end);
            core.refresh_owner();
        }
        // The loop's wait.
        let service = member_service_deadline(
            index,
            core.signals.owner(),
            core.signals.next_service(),
            core.interval(index),
        )
        .expect("a running source");
        let output = &mut outputs[index];
        let own = output.callback.map_or(output.next_frame(start), |at| {
            at.min(output.next_frame(start))
        });
        output.for_service = service < own;
        output.wake = service.min(own).max(end);
    }
}

/// Two equally fast outputs over a source serviced ten times a second. Their
/// frames service it; the wakeup for the deadline stays with the output whose
/// frame did, so none wakes for a service that frame has moved. The outputs'
/// vblanks may lie anyhow to each other: every offset within a frame counts.
#[test]
fn equally_fast_outputs_add_no_service_wakeups() {
    /// Routine services a frame just missed, per frame.
    const SERVICE_WAKEUPS_PER_FRAME: f64 = 0.02;

    let gpu = crate::scene_script_live::tests::gpu();
    for step in 0..17 {
        let phase = Duration::from_micros(step * 1_000 + 137);
        let mut core = empty_scene_core(&gpu, None, vec![60, 60], None);
        let wakeups = run(
            &mut core,
            phase,
            Duration::from_secs(1),
            Duration::from_secs(3),
        );
        assert!(
            wakeups.frames >= 350 && wakeups.in_frames >= 20,
            "{phase:?}: both outputs present and service: {wakeups:?}"
        );
        assert_eq!(
            wakeups.idle, 0,
            "{phase:?}: a wake found its service done: {wakeups:?}"
        );
        let extra = f64::from(wakeups.serviced) / f64::from(wakeups.frames);
        assert!(
            extra <= SERVICE_WAKEUPS_PER_FRAME,
            "{phase:?}: {extra:.3} service wakeups per frame: {wakeups:?}"
        );
    }
}
