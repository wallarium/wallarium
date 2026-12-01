//! Buffered frame timings for GUI measurements.

use std::{
    cell::RefCell,
    env,
    fs::File,
    io::{self, BufWriter, Write},
    rc::Rc,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, RenderingState};

use crate::AppWindow;

/// Flush cadence on a stream of rendered frames.
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// Keeps the frame log alive until the controller shuts down.
#[derive(Debug)]
pub(super) struct FrameStats {
    log: Rc<RefCell<Option<FrameLog<File>>>>,
}

impl FrameStats {
    /// Installs the notifier when `WLR_GUI_FRAME_STATS` names an output file.
    pub(super) fn install(window: &AppWindow) -> Option<Self> {
        let path = env::var_os("WLR_GUI_FRAME_STATS")?;
        let file = match File::create(&path) {
            Ok(file) => file,
            Err(error) => {
                let _ = writeln!(
                    io::stderr().lock(),
                    "wallarium-picker: WLR_GUI_FRAME_STATS: cannot open {path:?}: {error}"
                );
                return None;
            }
        };

        let start = Instant::now();
        // Anchors the elapsed column to CLOCK_MONOTONIC (what `Instant` reads on
        // Linux), so scripted input can be matched to frames.
        #[cfg(target_os = "linux")]
        {
            let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
            let micros = i128::from(now.tv_sec) * 1_000_000 + i128::from(now.tv_nsec) / 1_000;
            let _ = writeln!(&file, "# start_monotonic_us {micros}");
        }
        let log = Rc::new(RefCell::new(Some(FrameLog::new(file, start))));
        let render_log = Rc::downgrade(&log);
        if let Err(error) = window.window().set_rendering_notifier(move |state, _| {
            let Some(render_log) = render_log.upgrade() else {
                return;
            };
            let mut render_log = render_log.borrow_mut();
            let Some(log) = render_log.as_mut() else {
                return;
            };
            let result = match state {
                RenderingState::BeforeRendering => {
                    log.before = Some(Instant::now());
                    return;
                }
                RenderingState::AfterRendering => log.record_frame(Instant::now()),
                RenderingState::RenderingTeardown => log.writer.flush(),
                _ => return,
            };
            if let Err(error) = result
                && let Some(log) = render_log.take()
            {
                log.disable(&error);
            }
        }) {
            let _ = writeln!(
                io::stderr().lock(),
                "wallarium-picker: WLR_GUI_FRAME_STATS: cannot install rendering notifier: {error}"
            );
            return None;
        }
        Some(Self { log })
    }
}

impl Drop for FrameStats {
    fn drop(&mut self) {
        if let Some(mut log) = self.log.borrow_mut().take()
            && let Err(error) = log.writer.flush()
        {
            log.disable(&error);
        }
    }
}

#[derive(Debug)]
struct FrameLog<W: Write> {
    writer: BufWriter<W>,
    start: Instant,
    before: Option<Instant>,
    previous: Option<Instant>,
    last_flush: Instant,
}

impl<W: Write> FrameLog<W> {
    fn new(writer: W, start: Instant) -> Self {
        Self {
            writer: BufWriter::new(writer),
            start,
            before: None,
            previous: None,
            last_flush: start,
        }
    }

    fn record_frame(&mut self, after: Instant) -> io::Result<()> {
        let Some(before) = self.before.take() else {
            return Ok(());
        };
        let elapsed = after.duration_since(self.start).as_micros();
        let interval = self
            .previous
            .replace(after)
            .map_or(0, |previous| after.duration_since(previous).as_micros());
        let render = after.duration_since(before).as_micros();
        writeln!(self.writer, "{elapsed} {interval} {render}")?;
        if after.duration_since(self.last_flush) >= FLUSH_INTERVAL {
            self.writer.flush()?;
            self.last_flush = after;
        }
        Ok(())
    }

    fn disable(self, error: &io::Error) {
        let _ = writeln!(
            io::stderr().lock(),
            "wallarium-picker: WLR_GUI_FRAME_STATS: cannot write frame timings: {error}"
        );
        // Discard pending bytes so BufWriter's destructor cannot retry the write.
        drop(self.writer.into_parts());
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::{Duration, FrameLog, Instant};

    #[test]
    fn writes_elapsed_interval_and_render_time_in_microseconds() {
        let start = Instant::now();
        let mut log = FrameLog::new(Vec::new(), start);
        log.before = Some(start + Duration::from_micros(1_000));
        log.record_frame(start + Duration::from_micros(1_800))
            .unwrap();
        log.before = Some(start + Duration::from_micros(17_000));
        log.record_frame(start + Duration::from_micros(18_000))
            .unwrap();
        log.writer.flush().unwrap();
        assert_eq!(
            log.writer.get_ref().as_slice(),
            b"1800 0 800\n18000 16200 1000\n"
        );
    }

    #[test]
    fn flushes_at_one_second_of_frame_time() {
        let start = Instant::now();
        let mut log = FrameLog::new(Vec::new(), start);
        log.before = Some(start);
        log.record_frame(start + Duration::from_micros(100))
            .unwrap();
        assert!(log.writer.get_ref().is_empty());

        log.before = Some(start + Duration::from_millis(999));
        log.record_frame(start + Duration::from_secs(1)).unwrap();
        assert_eq!(
            log.writer.get_ref().as_slice(),
            b"100 0 100\n1000000 999900 1000\n"
        );

        log.before = Some(start + Duration::from_millis(1_001));
        log.record_frame(start + Duration::from_millis(1_002))
            .unwrap();
        assert_eq!(
            log.writer.get_ref().as_slice(),
            b"100 0 100\n1000000 999900 1000\n"
        );
    }
}
