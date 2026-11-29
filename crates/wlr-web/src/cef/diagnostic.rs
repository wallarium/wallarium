//! Best-effort forwarding of helper diagnostics to stderr.

use std::fmt;
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock, Weak};
use std::thread;
use std::time::Duration;

const QUEUE_CAPACITY: usize = 256;
const DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
static ACTIVE: OnceLock<Weak<Queue>> = OnceLock::new();

pub(super) fn start() -> Option<Drain> {
    let (queue, finished) = Queue::spawn(QUEUE_CAPACITY, |line| {
        io::stderr().write_all(line.as_bytes())
    })
    .ok()?;
    ACTIVE.set(Arc::downgrade(&queue)).ok()?;
    Some(Drain {
        queue: Some(queue),
        finished,
    })
}

pub(super) fn record(arguments: fmt::Arguments<'_>) {
    if let Some(queue) = ACTIVE.get().and_then(Weak::upgrade) {
        queue.record(arguments);
    } else {
        // No writer thread: a Chromium subprocess, early bootstrap or final exit.
        // None of these runs on the browser UI thread that sends the heartbeat.
        let _ = writeln!(io::stderr().lock(), "{arguments}");
    }
}

/// Closes the sender and gives the writer a bounded chance to finish at helper exit.
pub(super) struct Drain {
    queue: Option<Arc<Queue>>,
    finished: Receiver<()>,
}

impl Drop for Drain {
    fn drop(&mut self) {
        drop(self.queue.take());
        let _ = self.finished.recv_timeout(DRAIN_TIMEOUT);
    }
}

enum Message {
    Line(String),
    ReportDrops,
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
        if let Err(TrySendError::Full(_)) = self.sender.try_send(line) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
            // The writer may have emptied the queue since try_send returned Full.
            // Wake it in that case. If this send is also full, queued work wakes it.
            let _ = self.sender.try_send(Message::ReportDrops);
        }
    }
}

fn write_messages(
    receiver: Receiver<Message>,
    dropped: &AtomicUsize,
    mut write_line: impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    for message in receiver {
        if let Message::Line(line) = message {
            write_line(&line)?;
        }
        let count = dropped.swap(0, Ordering::SeqCst);
        if count != 0 {
            write_line(&format!("{count} diagnostic lines dropped\n"))?;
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
    fn diagnostic_after_writer_failure_reaches_stderr() {
        let output = child_stderr("failed-writer");
        assert!(
            output.lines().any(|line| line == FALLBACK_LINE),
            "diagnostic was lost after the writer disconnected: {output}"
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
