//! Best-effort forwarding of helper diagnostics to stderr.

use std::fmt;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

const QUEUE_CAPACITY: usize = 256;
pub(super) const DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
static ACTIVE: OnceLock<Weak<Queue>> = OnceLock::new();
static WRITER_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

pub(super) fn start() -> Option<Drain> {
    start_with(|| Queue::spawn(QUEUE_CAPACITY, write_stderr))
}

fn start_with(spawn: impl FnOnce() -> io::Result<(Arc<Queue>, Receiver<()>)>) -> Option<Drain> {
    let Ok((queue, finished)) = spawn() else {
        // The browser UI thread sends the heartbeat and must never wait for
        // stderr. Without a writer thread its diagnostics are dropped.
        WRITER_UNAVAILABLE.store(true, Ordering::Release);
        return None;
    };
    ACTIVE.set(Arc::downgrade(&queue)).ok()?;
    Some(Drain {
        queue: Some(queue),
        finished,
    })
}

pub(crate) fn record(arguments: fmt::Arguments<'_>) {
    if let Some(queue) = ACTIVE.get().and_then(Weak::upgrade) {
        queue.record(arguments);
    } else if !WRITER_UNAVAILABLE.load(Ordering::Acquire) {
        // No writer thread: a Chromium subprocess, early bootstrap or final exit.
        // None of these runs on the browser UI thread that sends the heartbeat.
        let _ = writeln!(io::stderr().lock(), "{arguments}");
    }
}

fn write_stderr(line: &str) -> io::Result<()> {
    io::stderr().lock().write_all(line.as_bytes())
}

/// Waits for already queued writes without closing the active queue.
pub(super) fn drain_before_exit(timeout: Duration) {
    if let Some(queue) = ACTIVE.get().and_then(Weak::upgrade) {
        queue.drain(timeout);
    }
}

/// Reports the final error within the same budget used to close the writer.
pub(super) fn report_exit_error(drain: Option<Drain>, error: &crate::WebError) {
    report_exit_error_with(drain, error, || Queue::spawn(1, write_stderr));
}

fn report_exit_error_with(
    mut drain: Option<Drain>,
    error: &crate::WebError,
    spawn: impl FnOnce() -> io::Result<(Arc<Queue>, Receiver<()>)>,
) {
    let started = Instant::now();
    let mut message = Message::Line(format!("CEF helper: {error}\n"));
    if let Some(drain) = &mut drain
        && let Some(queue) = &drain.queue
    {
        let sent = queue.send_before_timeout(message, started, DRAIN_TIMEOUT);
        if let Err(TrySendError::Full(_)) = sent {
            // Counted before close, so the writer still reports the loss.
            queue.dropped.fetch_add(1, Ordering::SeqCst);
        }
        drain.close(DRAIN_TIMEOUT.saturating_sub(started.elapsed()));
        match sent {
            Ok(()) | Err(TrySendError::Full(_)) => return,
            Err(TrySendError::Disconnected(unsent)) => message = unsent,
        }
    }
    if started.elapsed() >= DRAIN_TIMEOUT {
        return;
    }
    // Keep the fallback write off the exiting thread when a thread can start.
    // Subprocesses do not start a persistent writer before entering the
    // Chromium sandbox.
    match spawn() {
        Ok((queue, finished)) => {
            let _ = queue.sender.try_send(message);
            drop(queue);
            let _ = finished.recv_timeout(DRAIN_TIMEOUT.saturating_sub(started.elapsed()));
        }
        Err(_) => {
            // Final exit: no heartbeat depends on this thread any more, and
            // losing the reason for the exit is worse than a direct write.
            if let Message::Line(line) = &message {
                let _ = write_stderr(line);
            }
        }
    }
}

/// Closes the sender and gives the writer a bounded chance to finish at helper exit.
pub(super) struct Drain {
    queue: Option<Arc<Queue>>,
    finished: Receiver<()>,
}

impl Drain {
    fn close(&mut self, timeout: Duration) {
        if let Some(queue) = self.queue.take() {
            drop(queue);
            let _ = self.finished.recv_timeout(timeout);
        }
    }
}

impl Drop for Drain {
    fn drop(&mut self) {
        self.close(DRAIN_TIMEOUT);
    }
}

enum Message {
    Line(String),
    ReportDrops,
    Drain(Sender<()>),
}

struct Queue {
    sender: SyncSender<Message>,
    dropped: Arc<AtomicUsize>,
}

impl Queue {
    fn spawn(
        capacity: usize,
        write_line: impl FnMut(&str) -> io::Result<()> + Send + 'static,
    ) -> io::Result<(Arc<Self>, Receiver<()>)> {
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let (finish, finished) = mpsc::channel();
        let dropped = Arc::new(AtomicUsize::new(0));
        let writer_dropped = Arc::clone(&dropped);
        // Keep the writer detached so backpressure cannot make shutdown wait for a join.
        thread::Builder::new()
            .name("wlr-cef-diagnostic".into())
            .spawn(move || {
                let _ = write_messages(receiver, &writer_dropped, write_line);
                let _ = finish.send(());
            })?;
        Ok((Arc::new(Self { sender, dropped }), finished))
    }

    fn record(&self, arguments: fmt::Arguments<'_>) {
        let line = Message::Line(format!("{arguments}\n"));
        match self.sender.try_send(line) {
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::SeqCst);
                // The writer may have emptied the queue since try_send returned Full.
                // Wake it in that case. If this send is also full, queued work wakes it.
                let _ = self.sender.try_send(Message::ReportDrops);
            }
            // The writer exited on a stderr error. The caller may be the
            // browser UI thread, which never writes stderr synchronously
            // (web/no-sync-stderr-diagnostics): the line is dropped.
            Err(TrySendError::Disconnected(_)) | Ok(()) => {}
        }
    }

    fn drain(&self, timeout: Duration) {
        let started = Instant::now();
        let (sent, received) = mpsc::channel();
        if self
            .send_before_timeout(Message::Drain(sent), started, timeout)
            .is_ok()
        {
            let _ = received.recv_timeout(timeout.saturating_sub(started.elapsed()));
        }
    }

    fn send_before_timeout(
        &self,
        mut message: Message,
        started: Instant,
        timeout: Duration,
    ) -> Result<(), TrySendError<Message>> {
        loop {
            match self.sender.try_send(message) {
                Err(TrySendError::Full(unsent)) => {
                    let remaining = timeout.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return Err(TrySendError::Full(unsent));
                    }
                    message = unsent;
                    thread::sleep(remaining.min(Duration::from_millis(1)));
                }
                result => return result,
            }
        }
    }
}

fn write_messages(
    receiver: Receiver<Message>,
    dropped: &AtomicUsize,
    mut write_line: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    for message in receiver {
        if let Message::Line(line) = &message {
            write_line(line)?;
        }
        let count = dropped.swap(0, Ordering::SeqCst);
        if count != 0 {
            write_line(&format!("{count} diagnostic lines dropped\n"))?;
        }
        if let Message::Drain(drained) = message {
            let _ = drained.send(());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Read;
    use std::os::unix::fs::FileExt;
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    use super::*;

    const CHILD_MODE: &str = "WLR_WEB_TEST_DIAGNOSTIC_CHILD_MODE";
    const CHILD_FILTER: &str = "cef::diagnostic::tests::diagnostic_child";
    const STEP_TIMEOUT: Duration = Duration::from_secs(2);
    const FALLBACK_LINE: &str = "diagnostic after writer failure";
    const UNAVAILABLE_LINE: &str = "diagnostic without a writer thread";
    const EXIT_LINE: &str = "CEF helper: web probe limit: exit without a writer thread";

    fn child_stderr(mode: &str) -> String {
        let stderr = File::from(
            rustix::fs::memfd_create(c"cef-test-stderr", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
        );
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", CHILD_FILTER, "--nocapture"])
            .env(CHILD_MODE, mode)
            .env("WLR_WEB_TRACE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr.try_clone().unwrap()))
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let reap_deadline = Instant::now() + STEP_TIMEOUT;
                while child.try_wait().unwrap().is_none() && Instant::now() < reap_deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                panic!("diagnostic child timed out in {mode}");
            }
            thread::sleep(Duration::from_millis(5));
        };
        let mut bytes = [0; 4096];
        let count = stderr.read_at(&mut bytes, 0).unwrap();
        assert!(count < bytes.len(), "unexpected diagnostic output volume");
        let stderr = String::from_utf8(bytes[..count].to_vec()).unwrap();
        assert!(
            status.success(),
            "diagnostic child {mode}: {status}\n{stderr}"
        );
        stderr
    }

    #[test]
    fn diagnostic_child() {
        let Ok(mode) = std::env::var(CHILD_MODE) else {
            return;
        };
        match mode.as_str() {
            "helper-metrics" => {
                let mut metrics =
                    crate::cef_metrics::IoMetrics::new("pwrite", crate::cef_metrics::enabled());
                let diagnostics = start().expect("diagnostic writer started");
                // IoMetrics first reports five seconds after construction.
                thread::sleep(Duration::from_secs(5));
                let stderr = io::stderr().lock();
                let (serviced, done) = mpsc::channel();
                let _worker = thread::spawn(move || {
                    metrics.service();
                    let _ = serviced.send(());
                });
                let progress = done.recv_timeout(STEP_TIMEOUT);
                drop(stderr);
                assert!(
                    progress.is_ok(),
                    "helper metrics waited for the stderr lock"
                );
                drop(diagnostics);
            }
            "failed-writer" => {
                let (queue, finished) = Queue::spawn(1, |_| Err(io::ErrorKind::BrokenPipe.into()))
                    .expect("diagnostic writer started");
                assert!(ACTIVE.set(Arc::downgrade(&queue)).is_ok());
                record(format_args!("make diagnostic writer fail"));
                finished.recv_timeout(STEP_TIMEOUT).unwrap();
                record(format_args!("{FALLBACK_LINE}"));
            }
            "exit-spawn-failed" => {
                report_exit_error_with(
                    None,
                    &crate::WebError::Limit("exit without a writer thread"),
                    || Err(io::ErrorKind::WouldBlock.into()),
                );
            }
            "spawn-failed" => {
                assert!(start_with(|| Err(io::ErrorKind::WouldBlock.into())).is_none());
                record(format_args!("{UNAVAILABLE_LINE}"));
            }
            _ => panic!("unknown diagnostic child mode {mode}"),
        }
    }

    #[test]
    fn helper_io_metrics_report_while_stderr_is_locked() {
        let output = child_stderr("helper-metrics");
        assert!(
            output
                .lines()
                .any(|line| line.starts_with("CEF-transfer side=pwrite ")),
            "helper metrics summary was not drained: {output}"
        );
    }

    #[test]
    fn diagnostic_after_writer_failure_is_dropped_not_written_synchronously() {
        let output = child_stderr("failed-writer");
        assert!(
            !output.lines().any(|line| line == FALLBACK_LINE),
            "a diagnostic after the writer disconnected was written synchronously: {output}"
        );
    }

    #[test]
    fn final_error_is_written_directly_when_no_writer_thread_can_start() {
        let output = child_stderr("exit-spawn-failed");
        assert!(
            output.lines().any(|line| line == EXIT_LINE),
            "the final helper error was lost without a writer thread: {output}"
        );
    }

    #[test]
    fn writer_spawn_failure_never_writes_stderr_synchronously() {
        let output = child_stderr("spawn-failed");
        assert!(
            !output.lines().any(|line| line == UNAVAILABLE_LINE),
            "a diagnostic without a writer thread was written synchronously: {output}"
        );
    }

    #[test]
    fn drain_writes_the_last_line_and_keeps_the_queue_open() {
        let (writing, first_write) = mpsc::channel();
        let (release, unblock_writer) = mpsc::channel();
        let (line_written, written) = mpsc::channel();
        let mut writing = Some(writing);
        let (queue, finished) = Queue::spawn(1, move |line| {
            if let Some(writing) = writing.take() {
                writing.send(()).unwrap();
                unblock_writer.recv().unwrap();
            }
            line_written.send(line.to_owned()).unwrap();
            Ok(())
        })
        .unwrap();
        queue.record(format_args!("last line before exit"));
        first_write.recv_timeout(STEP_TIMEOUT).unwrap();

        let (done, drained) = mpsc::channel();
        let draining = Arc::clone(&queue);
        let _drainer = thread::spawn(move || {
            draining.drain(STEP_TIMEOUT);
            done.send(()).unwrap();
        });
        let while_blocked = drained.recv_timeout(Duration::from_millis(25));
        release.send(()).unwrap();
        assert_eq!(while_blocked, Err(mpsc::RecvTimeoutError::Timeout));
        drained.recv_timeout(STEP_TIMEOUT).unwrap();
        assert_eq!(written.try_recv().unwrap(), "last line before exit\n");

        queue.record(format_args!("after drain"));
        assert_eq!(written.recv_timeout(STEP_TIMEOUT).unwrap(), "after drain\n");
        drop(queue);
        finished.recv_timeout(STEP_TIMEOUT).unwrap();
    }

    #[test]
    fn drain_times_out_when_the_writer_is_blocked() {
        const TIMEOUT: Duration = Duration::from_millis(25);
        for fill_queue in [false, true] {
            let (writing, first_write) = mpsc::channel();
            let (release, unblock_writer) = mpsc::channel();
            let mut writing = Some(writing);
            let (queue, finished) = Queue::spawn(1, move |_| {
                if let Some(writing) = writing.take() {
                    writing.send(()).unwrap();
                    unblock_writer.recv().unwrap();
                }
                Ok(())
            })
            .unwrap();
            queue.record(format_args!("blocked write"));
            first_write.recv_timeout(STEP_TIMEOUT).unwrap();
            if fill_queue {
                queue.record(format_args!("queued behind blocked write"));
            }

            let (done, drained) = mpsc::channel();
            let _drainer = thread::spawn(move || {
                let started = Instant::now();
                queue.drain(TIMEOUT);
                done.send(started.elapsed()).unwrap();
            });
            let elapsed = drained.recv_timeout(STEP_TIMEOUT);
            release.send(()).unwrap();
            assert!(elapsed.unwrap() >= TIMEOUT);
            finished.recv_timeout(STEP_TIMEOUT).unwrap();
        }
    }

    #[test]
    fn final_error_is_written_before_the_queue_closes() {
        let (line_written, written) = mpsc::channel();
        let (queue, finished) = Queue::spawn(1, move |line| {
            line_written.send(line.to_owned()).unwrap();
            Ok(())
        })
        .unwrap();
        let drain = Drain {
            queue: Some(queue),
            finished,
        };
        let error = crate::WebError::Limit("final diagnostic");
        report_exit_error(Some(drain), &error);
        assert_eq!(
            written.try_recv().unwrap(),
            "CEF helper: web probe limit: final diagnostic\n"
        );
    }

    #[test]
    fn final_error_returns_while_a_full_queue_cannot_drain() {
        let (writing, first_write) = mpsc::channel();
        let (release, unblock_writer) = mpsc::channel();
        let mut writing = Some(writing);
        let (line_written, written) = mpsc::channel();
        let (queue, finished) = Queue::spawn(1, move |line| {
            if let Some(writing) = writing.take() {
                writing.send(()).unwrap();
                unblock_writer.recv().unwrap();
            }
            line_written.send(line.to_owned()).unwrap();
            Ok(())
        })
        .unwrap();
        queue.record(format_args!("blocked write"));
        first_write.recv_timeout(STEP_TIMEOUT).unwrap();
        queue.record(format_args!("queued behind blocked write"));
        let drain = Drain {
            queue: Some(queue),
            finished,
        };
        let (done, returned) = mpsc::channel();
        let _worker = thread::spawn(move || {
            report_exit_error(Some(drain), &crate::WebError::Limit("final diagnostic"));
            done.send(()).unwrap();
        });
        let result = returned.recv_timeout(STEP_TIMEOUT);
        release.send(()).unwrap();
        result.expect("final error reporting must finish while the writer is blocked");
        let lines: Vec<_> =
            std::iter::from_fn(|| written.recv_timeout(STEP_TIMEOUT).ok()).collect();
        assert!(
            lines
                .iter()
                .any(|line| line == "1 diagnostic lines dropped\n"),
            "the final error lost to a full queue must be counted: {lines:?}"
        );
    }

    #[test]
    fn full_sink_does_not_block_producer_and_reports_dropped_lines() {
        const TIMEOUT: Duration = Duration::from_secs(3);
        const CAPACITY: usize = 4;
        const LINES: usize = 16;

        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_read_timeout(Some(TIMEOUT)).unwrap();
        writer.set_nonblocking(true).unwrap();
        let mut padding = 0;
        loop {
            match writer.write(b"diagnostic 0\n") {
                Ok(n) => padding += n,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("fill diagnostic socket: {error}"),
            }
        }
        assert!(padding > 0);
        writer.set_nonblocking(false).unwrap();

        let (writing, first_write) = mpsc::channel();
        let mut writing = Some(writing);
        let (queue, finished) = Queue::spawn(CAPACITY, move |line| {
            if let Some(writing) = writing.take() {
                let _ = writing.send(());
            }
            writer.write_all(line.as_bytes())
        })
        .unwrap();
        let (produced, done) = mpsc::channel();
        let producer = thread::spawn(move || {
            queue.record(format_args!("diagnostic 0"));
            first_write.recv_timeout(TIMEOUT).unwrap();
            for index in 1..LINES {
                queue.record(format_args!("diagnostic {index}"));
            }
            produced.send(()).unwrap();
        });
        done.recv_timeout(TIMEOUT)
            .expect("diagnostic calls must finish while the socket is full");

        reader.read_exact(&mut vec![0; padding]).unwrap();
        producer.join().unwrap();
        let mut output = String::new();
        reader.read_to_string(&mut output).unwrap();
        finished.recv_timeout(TIMEOUT).unwrap();

        let accepted: Vec<_> = (0..=CAPACITY)
            .map(|index| format!("diagnostic {index}"))
            .collect();
        let summary = format!("{} diagnostic lines dropped", LINES - CAPACITY - 1);
        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.len(), accepted.len() + 1, "{output}");
        assert!(lines.contains(&summary.as_str()), "{output}");
        let delivered: Vec<_> = lines.into_iter().filter(|line| *line != summary).collect();
        assert_eq!(delivered, accepted);
    }
}
