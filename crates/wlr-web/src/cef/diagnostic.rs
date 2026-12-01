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
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    use super::*;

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
