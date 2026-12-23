//! A subscription that outlives the manager: it reconnects after a restart
//! and waits for a service that is not there yet. It speaks the core (decision
//! `protocol/watch-command`). Without a manager nothing wakes up, see
//! [`SocketWatch`].

use std::{
    io,
    ops::ControlFlow,
    path::Path,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{
    client::{Client, ClientError, ClientOptions},
    protocol::ErrorCode,
    socket_watch::{SocketWatch, Waker},
};

/// First pause after a manager that answers but gives no lasting
/// subscription; doubles up to [`LAST_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_millis(500);
/// Longest such pause.
const LAST_PAUSE: Duration = Duration::from_secs(60);
/// A subscription that lasted this long was a working one.
const LASTING: Duration = Duration::from_secs(10);

/// What [`follow`] reports.
#[derive(Debug, Clone, PartialEq)]
pub enum Followed {
    /// Connected; the manager names itself. A snapshot follows.
    Running {
        /// `server` of the hello, such as `wallarium/0.1.0`.
        server: String,
    },
    /// An event of the subscription, as the manager wrote it.
    Event(Value),
    /// No manager answers.
    Stopped,
    /// A manager of another version answers: events need its own client.
    Incompatible,
}

/// Why there is no subscription now, and what can end that.
enum Absent {
    /// Nobody listens: only a new socket changes it.
    Stopped,
    /// Another version: only another manager changes it.
    Incompatible,
    /// It answers but does not serve us: worth asking again.
    Refusing,
    /// It did not take the hello: a manager from before the core or, on a
    /// machine too busy to send it in time, any other. Worth asking again.
    Misunderstood,
}

/// Follows the manager at `socket` until `report` breaks. Each change of the
/// service's state is reported once.
///
/// # Errors
///
/// No descriptors are left to wait with.
pub fn follow(
    socket: &Path,
    options: &ClientOptions,
    pictures: bool,
    mut report: impl FnMut(Followed) -> ControlFlow<()>,
) -> io::Result<()> {
    let waker = Waker::new()?;
    let mut options = options.clone();
    // The absence is waited out here, by its watch.
    options.retry_missing = false;
    let client = Client::new(socket, options);
    let mut told: Option<Followed> = None;
    let mut pause = FIRST_PAUSE;
    let mut misunderstood = false;
    loop {
        // Before the attempt: a socket that appears during it is not missed.
        let watch = SocketWatch::new(socket);
        let absent = match client.subscribe_core(pictures) {
            // Ended early, by a stop or because we read too slowly: the next
            // attempt tells which.
            Ok((server, events)) => {
                if report(Followed::Running { server }).is_break() {
                    return Ok(());
                }
                told = None;
                let since = Instant::now();
                for event in events {
                    let Ok(event) = event else { break };
                    if report(Followed::Event(event)).is_break() {
                        return Ok(());
                    }
                }
                if since.elapsed() >= LASTING {
                    pause = FIRST_PAUSE;
                } else {
                    watch.wait(Some(pause), &waker);
                    pause = (pause * 2).min(LAST_PAUSE);
                }
                continue;
            }
            Err(error) => absent(&error),
        };
        let state = match absent {
            Absent::Incompatible => Some(Followed::Incompatible),
            // Once may be a late hello, twice is an old manager.
            Absent::Misunderstood => misunderstood.then_some(Followed::Incompatible),
            Absent::Stopped | Absent::Refusing => Some(Followed::Stopped),
        };
        misunderstood = matches!(absent, Absent::Misunderstood);
        if let Some(state) = state
            && told.as_ref() != Some(&state)
        {
            told = Some(state.clone());
            if report(state).is_break() {
                return Ok(());
            }
        }
        if matches!(absent, Absent::Refusing | Absent::Misunderstood) {
            watch.wait(Some(pause), &waker);
            pause = (pause * 2).min(LAST_PAUSE);
        } else {
            watch.wait(None, &waker);
        }
    }
}

fn absent(error: &ClientError) -> Absent {
    match error {
        ClientError::UnsupportedProtocol { .. } | ClientError::MissingCapability { .. } => {
            Absent::Incompatible
        }
        ClientError::NotRunning { .. } => Absent::Stopped,
        ClientError::Refused(error) if error.code == ErrorCode::InvalidRequest => {
            Absent::Misunderstood
        }
        _ => Absent::Refusing,
    }
}
