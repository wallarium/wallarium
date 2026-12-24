//! The manager CLI speaks the control protocol through `wlr_control::client`.
//! A successful hello is required before any command. `quiesce` pins the
//! manager before hello and succeeds only after that process exits; for one that
//! leaves by itself its Store answers.
//!
//! Commands find the manager through [`wlr_control::discovery`], like every
//! other client; only `quiesce`, which the service calls on itself, is always
//! given its state directory.

use std::{
    io::ErrorKind,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::process::Pid;
use serde_json::{Value, json};
use wlr_control::{
    client::{Client, ClientError, ClientOptions},
    discovery::{self, Endpoint, SOCKET_ENV, Source},
    framing::FrameError,
    protocol::{
        AbsentCode, AbsentWallpaper, DesiredConfig, DesktopMode, ErrorBody, ErrorCode, OutputSet,
        RefusedKey, Reply, Request, SettingsChange, Status, WithoutEffect, parse_manager_settings,
    },
};

use wlr_host_env::ServiceStart;
use wlr_process::exit_watch::ExitWatch;

use super::{CLIENT_RETRY_BUDGET, QUIESCE_CLIENT_BUDGET};

const CLIENT_NAME: &str = concat!("wallarium-cli/", env!("CARGO_PKG_VERSION"));
const INSTALL_GUIDE: &str = "https://github.com/wallarium/wallarium/blob/main/docs/user/install.md";
const PROTOCOL_MISMATCH: &str = "manager is running a different control protocol version. Restart the service with the matching version";
const OLDER_SERVICE: &str = "the running wallpaper service does not have this command. Restart the service so that it is of the same version as this program";

/// Sends the CLI request `cli` (`command`, `outputs`, `config`, validated by
/// `manager_runtime::cli`) as a control command, printing the result as JSON on
/// stdout. A refusal is printed as `{"ok":false,"code":…,"error":…}` and
/// fails the command. `state_dir` names one manager; without it the command
/// goes to the one [`discovery::discover`] finds.
pub(super) fn run(state_dir: Option<&Path>, cli: &Value) -> Result<()> {
    let endpoint = discovery::discover(state_dir)?;
    let client = Client::new(endpoint.path(), ClientOptions::new(CLIENT_NAME));
    let request = match request_from_cli(cli)? {
        Some(request) => request,
        // `set-settings` with single settings: the others as status reports
        // them, with these changed.
        None => {
            let manager = match client.request(Request::Status {}) {
                Ok(Reply::Status(status)) => status.settings,
                Ok(other) => bail!("status answered {other:?}"),
                Err(error) => return answer(Err(error), &endpoint),
            };
            let mut section = serde_json::to_value(manager)?;
            merge(&mut section, &cli["change"]);
            Request::SetSettings {
                manager: parse_manager_settings(section).context("invalid settings")?,
            }
        }
    };
    let chosen: Vec<String> = match &request {
        Request::Change(change) => change.wallpaper_chosen_for().map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    let reply = client.request(request);
    let told = match &reply {
        Ok(Reply::Changed {
            without_effect,
            status,
            ..
        }) => told(&chosen, without_effect, status),
        _ => Ok(()),
    };
    answer(reply, &endpoint)?;
    told
}

/// What a person has to know of an accepted change besides the state after it:
/// settings that do nothing, and as an error the `chosen` wallpapers that this
/// machine cannot show.
fn told(chosen: &[String], without_effect: &[WithoutEffect], status: &Status) -> Result<()> {
    for line in without_effect {
        // `Scene`, `Video`, `Web`.
        eprintln!(
            "note: {} does nothing for a wallpaper of the kind {:?}",
            line.key, line.kind
        );
    }
    let outputs = status.outputs.iter();
    let absent: String = outputs
        .filter(|output| chosen.contains(&output.name))
        .filter_map(|output| {
            let absent = output.absent.as_ref()?;
            let name = output.wallpaper.as_deref().unwrap_or("?");
            let stays = match output.desired {
                Some(_) => "; the previous wallpaper stays",
                None => "",
            };
            Some(format!(
                "\n  {}: {}{stays}",
                output.name,
                missing(name, absent)
            ))
        })
        .collect();
    ensure!(
        absent.is_empty(),
        "the change is accepted, but a chosen wallpaper cannot be shown:{absent}"
    );
    Ok(())
}

/// Why the wallpaper called `name` cannot be shown and what to do.
fn missing(name: &str, absent: &AbsentWallpaper) -> String {
    let reason = absent.reason.as_deref().unwrap_or("no reason given");
    match absent.code {
        AbsentCode::NotFound => format!(
            "there is no wallpaper {name} on this machine: check the name, or add its folder to the library"
        ),
        AbsentCode::BaseNotFound => format!(
            "{name} is a preset, and the wallpaper {} it is made for is not on this machine",
            absent.base.as_deref().unwrap_or("?")
        ),
        AbsentCode::Unsupported => format!("Wallarium does not run {name}: {reason}"),
        AbsentCode::Broken => format!("{name} is damaged: {reason}"),
    }
}

/// Writes the keys of `change` into `section`, section by section.
fn merge(section: &mut Value, change: &Value) {
    match change {
        Value::Object(fields) => {
            for (key, value) in fields {
                merge(&mut section[key], value);
            }
        }
        value => *section = value.clone(),
    }
}

/// Prints the reply to a CLI request to `endpoint` or reports the failure.
fn answer(reply: Result<Reply, ClientError>, endpoint: &Endpoint) -> Result<()> {
    match reply {
        Ok(reply) => {
            println!("{}", serde_json::to_string_pretty(&reply)?);
            Ok(())
        }
        Err(ClientError::Refused(error)) => refused(&error, false),
        Err(ClientError::FailedAfterAccept(error)) => refused(&error, true),
        Err(error @ ClientError::NotRunning { .. }) => Err(error).context(not_running(endpoint)),
        Err(error) => {
            let context = request_error_context(&error, "manager request failed");
            Err(error).context(context)
        }
    }
}

/// What to do when no manager answers at `endpoint`. Only the runtime link
/// speaks for the service of this session; an explicit address is named, since
/// it is what may be wrong. The link belongs to the first live manager and
/// another one does not take it over (decision
/// `protocol/no-hijack-live-manager`), so a missing link does not prove that
/// no manager runs.
fn not_running(endpoint: &Endpoint) -> String {
    let socket = endpoint.path().display();
    match endpoint.source() {
        Source::RuntimeLink => format!(
            "the wallpaper service is not running{}\n\
             If a service still runs with a state directory of its own, name it with --state-dir",
            match ServiceStart::of_this_host() {
                ServiceStart::Command(command) => format!(". Start it with: {command}"),
                ServiceStart::NotInstalled => format!(
                    ": Wallarium is not installed as a service here. How to install it: {INSTALL_GUIDE}"
                ),
                ServiceStart::Unknown(error) => format!(
                    ". How to start it is unknown, the installation file cannot be used: {error}"
                ),
            }
        ),
        Source::StateDir => format!(
            "no wallpaper service runs with --state-dir {}",
            endpoint
                .path()
                .parent()
                .unwrap_or(endpoint.path())
                .display()
        ),
        Source::Environment => format!(
            "no wallpaper service answers at ${SOCKET_ENV} ({socket}); unset it to reach the service of this session"
        ),
    }
}

/// `manager watch`: the subscription as lines of JSON, for shell scripts. It
/// adds nothing to the protocol but whether the service is there.
pub(super) fn watch(mut args: impl Iterator<Item = String>) -> Result<()> {
    use std::io::Write as _;
    use wlr_control::follow::{Followed, follow};

    let (mut pictures, mut directory) = (false, None);
    while let Some(option) = args.next() {
        match option.as_str() {
            "--pictures" => pictures = true,
            "--state-dir" => {
                let value = args.next().context("--state-dir needs a directory")?;
                directory = Some(std::path::PathBuf::from(value));
            }
            other => bail!("unknown watch option {other:?}"),
        }
    }
    // Once: the address is right before the service's first start and stays.
    let socket = discovery::discover(directory.as_deref())?.into_path();
    end_with_the_reader()?;
    let line = |followed: Followed| -> Result<()> {
        let service = |state: &str| json!({"type":"service","state":state});
        let line = match followed {
            Followed::Running { server } => {
                json!({"type":"service","state":"running","server":server})
            }
            Followed::Stopped => service("stopped"),
            Followed::Incompatible => service("incompatible"),
            Followed::Event(event) => event,
        };
        let mut out = std::io::stdout().lock();
        serde_json::to_writer(&mut out, &line)?;
        out.write_all(b"\n")?;
        out.flush()?;
        Ok(())
    };
    let options = ClientOptions::new(CLIENT_NAME);
    // The only failure is a reader that went away.
    follow(&socket, &options, pictures, |followed| {
        match line(followed) {
            Ok(()) => std::ops::ControlFlow::Continue(()),
            Err(_) => std::ops::ControlFlow::Break(()),
        }
    })
    .context("waiting for the wallpaper service")
}

/// Ends the process once nobody reads its output any more, also while there is
/// nothing to print.
fn end_with_the_reader() -> Result<()> {
    use rustix::event::{PollFd, PollFlags, poll};
    let output = std::os::fd::AsFd::as_fd(&std::io::stdout()).try_clone_to_owned()?;
    std::thread::Builder::new()
        .name("watch-reader".into())
        .spawn(move || {
            // Only a hangup or an error is reported without a requested event.
            while matches!(
                poll(&mut [PollFd::new(&output, PollFlags::empty())], None),
                Err(rustix::io::Errno::INTR)
            ) {}
            std::process::exit(0);
        })?;
    Ok(())
}

/// Fail promptly if a connected manager does not answer the initial hello.
const QUIESCE_HELLO_WAIT: Duration = Duration::from_secs(7);
const _: () = assert!(
    QUIESCE_HELLO_WAIT.as_secs() < QUIESCE_CLIENT_BUDGET.as_secs(),
    "the hello wait must be shorter than the whole ExecStop budget"
);

/// `manager quiesce`: stop the manager and wait for its process to exit,
/// within the whole ExecStop budget.
pub(super) fn quiesce(directory: &Path) -> Result<()> {
    quiesce_with_deadline(
        directory,
        Instant::now() + QUIESCE_CLIENT_BUDGET,
        QUIESCE_HELLO_WAIT,
        service_process()?,
    )
}

/// The service's process, which systemd names to ExecStop in `$MAINPID` while
/// it lives, pinned before anything is asked of it.
fn service_process() -> Result<Option<ExitWatch>> {
    let Ok(pid) = std::env::var("MAINPID") else {
        return Ok(None);
    };
    let pid = pid.parse().ok().and_then(Pid::from_raw);
    let pid = pid.context("$MAINPID is not a process id")?;
    let watch = ExitWatch::of_pid(pid).context("pinning the service's process")?;
    Ok(Some(watch))
}

/// [`quiesce`] with an explicit deadline and hello wait. The offer, result
/// and process exit share that deadline. Prints the
/// certificate `{"ok":true,"quiescent":true,"state_present",
/// "from_revision","revision"}` (the form installers read) only after the
/// pinned manager exited. A refusal is printed as `{"ok":false,"code",
/// "error","after_accept"}` and fails the command.
///
/// `service` may be leaving by itself: the session ended while systemd stops
/// the unit. It then refuses, drops the connection or is gone already, and
/// what it left in its Store is the answer ([`left_quiescent`]).
pub(super) fn quiesce_with_deadline(
    directory: &Path,
    deadline: Instant,
    hello_wait: Duration,
    mut service: Option<ExitWatch>,
) -> Result<()> {
    let mut options = ClientOptions::new(CLIENT_NAME);
    options.retry_budget = CLIENT_RETRY_BUDGET;
    options.reply_wait = hello_wait;
    let client = Client::discover(Some(directory), options)?;
    let error = match client.quiesce(deadline) {
        Ok(done) => {
            certify(done.state_present, done.from_revision, done.revision);
            return Ok(());
        }
        Err(error) => error,
    };
    let left = match (leaving(&error), &mut service) {
        (None, _) => false,
        (Some(wait), Some(service)) => exited(service, deadline.min(Instant::now() + wait))?,
        // Not an ExecStop, or the service had ended before it.
        (Some(_), None) => matches!(error, ClientError::NotRunning { .. }),
    };
    if left {
        return left_quiescent(directory);
    }
    match error {
        ClientError::Refused(error) => refused_quiesce(&error, false),
        ClientError::FailedAfterAccept(error) => refused_quiesce(&error, true),
        error => {
            let context = request_error_context(&error, "manager quiesce failed");
            Err(error).context(context)
        }
    }
}

/// How long the service is worth waiting for after `error`; `None` when the
/// error says that it lives and does not leave by itself: it refused for another
/// reason, speaks another protocol (a release before an update) or is silent.
fn leaving(error: &ClientError) -> Option<Duration> {
    match error {
        ClientError::Refused(refusal) if refusal.code == ErrorCode::Terminating => {
            Some(QUIESCE_CLIENT_BUDGET)
        }
        // A service that leaves stops listening before its last save and removes
        // the socket after it. Without a socket it is about to end, or it only
        // starts and stays.
        ClientError::NotRunning { source, .. } if source.kind() == ErrorKind::NotFound => {
            Some(CLIENT_RETRY_BUDGET)
        }
        ClientError::NotRunning { .. } => Some(QUIESCE_CLIENT_BUDGET),
        // It has ended between the connection and the answer.
        ClientError::ClosedBeforeReply
        | ClientError::NotQuiesced(_)
        | ClientError::Frame(FrameError::Incomplete { .. }) => Some(QUIESCE_CLIENT_BUDGET),
        ClientError::Frame(FrameError::Io(error)) => {
            let closed = matches!(
                error.kind(),
                ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
            );
            closed.then_some(QUIESCE_CLIENT_BUDGET)
        }
        ClientError::ResultLost { cause } => leaving(cause),
        ClientError::Unavailable { last, .. } => leaving(last),
        _ => None,
    }
}

fn exited(process: &mut ExitWatch, deadline: Instant) -> Result<bool> {
    // `wait` reports EINTR as "not yet".
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if process
            .wait(left)
            .context("waiting for the service's process")?
        {
            return Ok(true);
        }
        if left.is_zero() {
            return Ok(false);
        }
    }
}

/// The manager has ended without an answer. A clean end is the last thing it
/// saves.
fn left_quiescent(directory: &Path) -> Result<()> {
    let state = crate::config::read_boot_state(directory)?;
    ensure!(
        !state.as_ref().is_some_and(|state| state.runtime_active),
        "the manager ended without proving the end of its wallpapers"
    );
    let revision = state.as_ref().map_or(0, |state| state.revision);
    certify(state.is_some(), revision, revision);
    Ok(())
}

fn certify(state_present: bool, from_revision: u64, revision: u64) {
    println!(
        "{}",
        json!({"ok":true,"quiescent":true,"state_present":state_present,
            "from_revision":from_revision,"revision":revision})
    );
}

fn request_error_context(error: &ClientError, otherwise: &'static str) -> &'static str {
    match error {
        ClientError::UnsupportedProtocol { .. } => PROTOCOL_MISMATCH,
        ClientError::MissingCapability { .. } => OLDER_SERVICE,
        _ => otherwise,
    }
}

fn refused_quiesce(error: &ErrorBody, accepted: bool) -> Result<()> {
    println!(
        "{}",
        json!({"ok":false,"code":error.code,"error":error.message,"after_accept":accepted})
    );
    if accepted {
        bail!(
            "manager did not prove quiescence ({}): {}",
            error.code,
            error.message
        )
    }
    bail!(
        "manager refused quiesce ({}): {}",
        error.code,
        error.message
    )
}

fn refused(error: &ErrorBody, accepted: bool) -> Result<()> {
    let mut report = json!({
        "ok": false,
        "code": error.code,
        "error": error.message,
        "after_accept": accepted,
    });
    // A stale precondition shows what to base the next attempt on.
    if let Some(assignment) = &error.assignment {
        report["assignment"] = serde_json::to_value(assignment)?;
    }
    if let Some(audio) = &error.audio {
        report["audio"] = serde_json::to_value(audio)?;
    }
    if !error.refused.is_empty() {
        report["refused"] = serde_json::to_value(&error.refused)?;
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    match error.code {
        ErrorCode::ChangeRefused => bail!(
            "nothing was changed ({}). Correct and send again:{}",
            error.code,
            error.refused.iter().map(correction).collect::<String>()
        ),
        ErrorCode::ConfigInvalid => bail!(
            "nothing was changed ({}): the settings file has a mistake. \
             \"wallarium config check\" says where and what to write instead",
            error.code
        ),
        ErrorCode::ConfigReadOnly => bail!(
            "nothing was changed ({}): the settings file is read-only. \
             Change it where it is made, or make it writable",
            error.code
        ),
        _ => bail!("manager request refused ({})", error.code),
    }
}

/// A line about a key of a change that does not fit: what to do about it.
fn correction(refused: &RefusedKey) -> String {
    let advice = match refused.code.as_str() {
        "unknown-key" => "there is no such key",
        "unknown-wallpaper-key" => {
            "there is no such key; what the wallpaper itself offers goes into \"properties\""
        }
        "belongs-to" => "this key belongs to another part of the change, as in config.toml",
        "wrong-value" => "the key does not take this value; write it as in config.toml",
        "wrong-name" => {
            "this names no wallpaper: write a Workshop number, a folder name or a path from / or ~/"
        }
        "workshop-address" => "write the number at the end of the address, not the address",
        "unknown-monitor" => {
            "this monitor has never been connected; \"wallarium manager status\" lists the known ones"
        }
        "no-monitors" => "name at least one monitor in \"outputs\"",
        "twice" => "it is there twice; leave one",
        "same-on-every-monitor" => {
            "this is the same on every monitor; leave \"outputs\" out or move the key to an entry without it"
        }
        "unknown-property" => {
            "the wallpaper has no such property; \"wallarium inspect --json FOLDER\" lists them"
        }
        "wrong-property-value" => {
            "the property does not take this value; \"wallarium inspect --json FOLDER\" lists what fits"
        }
        // A newer service may know more reasons.
        code => code,
    };
    let similar = refused.similar.as_ref();
    let similar = similar.map(|key| format!("; did you mean {key}?"));
    format!(
        "\n  {}: {advice}{}",
        refused.key,
        similar.unwrap_or_default()
    )
}

/// The control protocol form of a CLI request already validated by `manager_runtime::cli`;
/// `None` for `set-settings` with single settings, which needs the current
/// settings first.
fn request_from_cli(cli: &Value) -> Result<Option<Request>> {
    let outputs = cli["outputs"]
        .as_array()
        .map(|names| {
            let names = names
                .iter()
                .map(|name| {
                    name.as_str()
                        .map(str::to_owned)
                        .context("invalid output name")
                })
                .collect::<Result<Vec<_>>>()?;
            OutputSet::new(names).map_err(|error| anyhow::anyhow!("--output: {error}"))
        })
        .transpose()?;
    Ok(Some(
        match cli["command"].as_str().context("manager command missing")? {
            "status" => Request::Status {},
            "start" => Request::Start { outputs },
            "stop" => Request::Stop { outputs },
            "recover" => Request::Recover { outputs },
            "pause" => Request::Pause { outputs },
            "resume" => Request::Resume { outputs },
            "change" => {
                let change: SettingsChange = serde_json::from_value(cli["config"].clone())
                    .context("this is not a change of settings. \"wallarium manager --help\" shows the form")?;
                ensure!(
                    !change.is_empty(),
                    "the change names no settings, so there is nothing to do"
                );
                Request::Change(change)
            }
            "apply" => Request::Apply {
                config: serde_json::from_value::<DesiredConfig>(cli["config"].clone())
                    .context("apply config does not fit the control protocol")?,
                outputs,
            },
            "desktop-policy" => Request::DesktopPolicy {
                mode: match cli["config"]["mode"].as_str() {
                    Some("off") => DesktopMode::Off,
                    Some("auto") => DesktopMode::Auto,
                    Some("niri") => bail!("desktop policy mode \"niri\" was renamed to \"auto\""),
                    _ => bail!("unsupported desktop policy mode"),
                },
            },
            "set-assignment" => {
                let mut body = cli["config"].clone();
                let fields = body
                    .as_object_mut()
                    .context("set-assignment config must be a JSON object")?;
                ensure!(
                    !fields.contains_key("type"),
                    "set-assignment config takes only assignments, expected_assignment and wallpapers"
                );
                fields.insert("type".into(), json!("set-assignment"));
                let request = serde_json::from_value::<Request>(body)
                    .context("set-assignment config does not fit the control protocol")?;
                ensure!(
                    matches!(request, Request::SetAssignment { .. }),
                    "set-assignment config is not a set-assignment"
                );
                request
            }
            "set-wallpaper-audio" => {
                let mut body = cli["config"].clone();
                let fields = body
                    .as_object_mut()
                    .context("set-wallpaper-audio config must be a JSON object")?;
                ensure!(
                    !fields.contains_key("type"),
                    "set-wallpaper-audio config takes only wallpaper, audio and expected_audio"
                );
                fields.insert("type".into(), json!("set-wallpaper-audio"));
                let request = serde_json::from_value::<Request>(body)
                    .context("set-wallpaper-audio config does not fit the control protocol")?;
                ensure!(
                    matches!(request, Request::SetWallpaperAudio { .. }),
                    "set-wallpaper-audio config is not a set-wallpaper-audio"
                );
                request
            }
            "forget-output" => Request::ForgetOutput {
                outputs: outputs.context("forget-output requires --output")?,
            },
            "set-settings" if cli.get("config").is_none() => return Ok(None),
            "set-settings" => Request::SetSettings {
                // The section is complete: a misspelt key would silently
                // reset that setting to its default.
                manager: parse_manager_settings(cli["config"].clone())
                    .context("invalid set-settings config")?,
            },
            other => bail!("{other} is not a CLI command of the control protocol"),
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, DirBuilder},
        io::{BufRead, BufReader, Read, Write},
        os::unix::{
            fs::DirBuilderExt,
            net::{UnixListener, UnixStream},
        },
        process::{Command, Stdio},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
    };

    use wlr_control::{
        framing::{FrameError, FrameReader, write_frame},
        protocol::{Capability, ClientFrame, Offer, ServerFrame, ServerHello},
    };

    use super::*;

    /// A manager executes `pause`, then answers with a frame the client
    /// cannot decode. The command may have run, so the CLI must report the
    /// failure without repeating the command.
    #[test]
    fn undecodable_reply_after_the_request_fails_without_retry() {
        let directory = directory("undecodable");
        let socket = directory.join("manager.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let executed = Arc::new(AtomicUsize::new(0));
        let (seen, ran) = (Arc::clone(&connections), Arc::clone(&executed));
        let server = thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < until {
                let Ok((stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                if seen.fetch_add(1, Ordering::SeqCst) > 0 {
                    continue; // a repeat: counted, then dropped
                }
                stream.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut writer = stream;
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.contains("\"hello\""), "{line}");
                writer
                    .write_all(
                        format!(
                            "{{\"hello\":{{\"protocol\":{},\"server\":\"test/1\",\"capabilities\":[]}}}}\n",
                            wlr_control::protocol::PROTOCOL_VERSION
                        )
                        .as_bytes(),
                    )
                    .unwrap();
                line.clear();
                reader.read_line(&mut line).unwrap();
                assert!(line.contains("\"pause\""), "{line}");
                ran.fetch_add(1, Ordering::SeqCst);
                let id: Value = serde_json::from_str(&line).unwrap();
                writer
                    .write_all(
                        format!(
                            "{{\"id\":{},\"result\":{{\"type\":\"from-the-future\"}}}}\n",
                            id["id"]
                        )
                        .as_bytes(),
                    )
                    .unwrap();
            }
        });
        let result = run(Some(&directory), &json!({"command":"pause"}));
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&directory);
        assert!(result.is_err(), "an undecodable reply is a failure");
        assert_eq!(executed.load(Ordering::SeqCst), 1);
        assert_eq!(
            connections.load(Ordering::SeqCst),
            1,
            "the executed command was sent again"
        );
    }

    /// A private directory for a fake manager socket.
    fn directory(tag: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "wlr-app-manager-client-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        DirBuilder::new().mode(0o700).create(&directory).unwrap();
        directory
    }

    /// A manager that serves `answers.len()` connections in turn: hello,
    /// one request, then the frame `answers[i]` gives for that request's id.
    /// Returns the `request` members it read.
    fn fake_manager(
        directory: &Path,
        answers: Vec<fn(u64) -> Value>,
    ) -> thread::JoinHandle<Vec<Value>> {
        let listener = UnixListener::bind(directory.join("manager.sock")).unwrap();
        thread::spawn(move || {
            let mut requests = Vec::new();
            for answer in answers {
                let mut peer = fake_manager_peer(&listener);
                let frame: Value = peer.read().unwrap().unwrap();
                requests.push(frame["request"].clone());
                let id = frame["id"].as_u64().unwrap();
                write_frame(peer.get_mut(), &answer(id)).unwrap();
            }
            requests
        })
    }

    fn fake_manager_peer(listener: &UnixListener) -> FrameReader<UnixStream> {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut peer = FrameReader::new(stream);
        assert!(matches!(peer.read().unwrap(), Some(ClientFrame::Hello(_))));
        write_frame(
            peer.get_mut(),
            &ServerFrame::Hello(ServerHello {
                contract: wlr_control::protocol::Contract::PROTOCOL,
                server: "test/1".into(),
                capabilities: vec![
                    Capability::SetAssignment,
                    Capability::AssignmentPrecondition,
                    Capability::Settings,
                    Capability::WallpaperAudio,
                    Capability::Change,
                ],
            }),
        )
        .unwrap();
        peer
    }

    fn quiesce_request(listener: &UnixListener) -> (FrameReader<UnixStream>, u64) {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};

        let mut fds = [PollFd::new(listener, PollFlags::IN)];
        let timeout = Timespec::try_from(Duration::from_secs(5)).unwrap();
        assert_eq!(
            poll(&mut fds, Some(&timeout)).unwrap(),
            1,
            "quiesce client did not connect"
        );
        let mut peer = fake_manager_peer(listener);
        let Some(ClientFrame::Request {
            id,
            request: Request::Quiesce {},
        }) = peer.read().unwrap()
        else {
            panic!("expected a quiesce request");
        };
        (peer, id)
    }

    const QUIESCE_HELLO_WAIT_TEST: Duration = Duration::from_millis(200);
    const QUIESCE_PEER_DIRECTORY: &str = "WLR_TEST_LATE_QUIESCE_PEER_DIRECTORY";

    fn quiesce_offer(id: u64) -> ServerFrame {
        ServerFrame::Offer {
            id,
            offer: Offer {
                token: 4,
                meaning: "quiesce-request".into(),
            },
        }
    }

    #[test]
    fn late_quiesce_offer_within_budget_is_accepted() {
        // Run the fake manager in a separate process so the pinned peer can exit.
        if let Some(directory) = std::env::var_os(QUIESCE_PEER_DIRECTORY) {
            let listener = UnixListener::bind(Path::new(&directory).join("manager.sock")).unwrap();
            println!("QUIESCE-PEER-READY");
            let (mut peer, id) = quiesce_request(&listener);
            thread::sleep(Duration::from_millis(600));
            write_frame(peer.get_mut(), &quiesce_offer(id)).unwrap();
            assert!(matches!(
                peer.read().unwrap(),
                Some(ClientFrame::Accept { id: accept_id, token: 4 }) if accept_id == id
            ));
            write_frame(
                peer.get_mut(),
                &ServerFrame::Result {
                    id,
                    reply: Reply::Quiesced {
                        state_present: true,
                        from_revision: 3,
                        revision: 4,
                    },
                },
            )
            .unwrap();
            return;
        }

        let directory = directory("late-offer");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "manager_runtime::client::tests::late_quiesce_offer_within_budget_is_accepted",
                "--nocapture",
            ])
            .env(QUIESCE_PEER_DIRECTORY, &directory)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            assert_ne!(
                stdout.read_line(&mut line).unwrap(),
                0,
                "fake manager did not start"
            );
            if line.contains("QUIESCE-PEER-READY") {
                break;
            }
            line.clear();
        }
        let result = quiesce_with_deadline(
            &directory,
            Instant::now() + Duration::from_secs(5),
            QUIESCE_HELLO_WAIT_TEST,
            None,
        );
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().unwrap();
        fs::remove_dir_all(&directory).unwrap();
        assert!(
            result.is_ok(),
            "the late offer should be accepted: {result:?}"
        );
        assert!(status.success(), "fake manager failed: {status}");
    }

    /// `answer` of a manager to `quiesce`, whose process as systemd names it
    /// goes on for `service` seconds.
    fn quiesce_answered(
        name: &str,
        service: &str,
        answer: impl FnOnce(UnixListener) + Send + 'static,
    ) -> Result<()> {
        let directory = directory(name);
        let listener = UnixListener::bind(directory.join("manager.sock")).unwrap();
        let manager = thread::spawn(move || answer(listener));
        let mut service = Command::new("sleep").arg(service).spawn().unwrap();
        let pinned = ExitWatch::of_pid(Pid::from_child(&service)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        let hello = Duration::from_millis(500);
        let result = quiesce_with_deadline(&directory, deadline, hello, Some(pinned));
        let _ = service.kill();
        service.wait().unwrap();
        manager.join().unwrap();
        fs::remove_dir_all(&directory).unwrap();
        result
    }

    fn refuse(listener: &UnixListener, code: ErrorCode) {
        let (mut peer, id) = quiesce_request(listener);
        let error = ErrorBody::new(code, "refused");
        let id = Some(id);
        write_frame(peer.get_mut(), &ServerFrame::Error { id, error }).unwrap();
    }

    /// The session ended while systemd stops the unit.
    #[test]
    fn quiesce_waits_for_a_manager_that_leaves() {
        quiesce_answered("terminating", "1", |listener| {
            refuse(&listener, ErrorCode::Terminating);
        })
        .expect("it left a clean Store");
        quiesce_answered("dropped", "1", |listener| {
            drop(quiesce_request(&listener));
        })
        .expect("it left a clean Store");
        quiesce_answered("deaf", "3", drop).expect("it left a clean Store");
    }

    /// Whatever else it answers, it stays: systemd has to end it, now.
    #[test]
    fn quiesce_does_not_wait_for_a_manager_that_stays() {
        fn at_once(name: &str, answer: impl FnOnce(UnixListener) + Send + 'static) {
            let started = Instant::now();
            quiesce_answered(name, "60", answer).expect_err("it is still there");
            assert!(started.elapsed() < Duration::from_secs(4), "{name}");
        }
        at_once("older-release", |listener| {
            let (mut stream, _) = listener.accept().unwrap();
            let refusal = json!({"error":{"code":"unsupported-protocol",
                "message":"protocol 2 is supported","supported":{"min":2,"max":2}}});
            writeln!(stream, "{refusal}").unwrap();
            let _ = stream.read(&mut [0; 512]);
        });
        at_once("recovery", |listener| {
            refuse(&listener, ErrorCode::RecoveryRequired);
        });
        at_once("silent", |listener| {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read_to_end(&mut Vec::new());
        });
    }

    #[test]
    fn quiesce_offer_after_the_deadline_is_rejected() {
        let directory = directory("expired-offer");
        let listener = UnixListener::bind(directory.join("manager.sock")).unwrap();
        let started = Instant::now();
        let budget = Duration::from_millis(800);
        let deadline = started + budget;
        let manager = thread::spawn(move || {
            let (mut peer, id) = quiesce_request(&listener);
            let offer_at = deadline + Duration::from_millis(200);
            thread::sleep(offer_at.saturating_duration_since(Instant::now()));
            match write_frame(peer.get_mut(), &quiesce_offer(id)) {
                Ok(()) => {}
                Err(FrameError::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                    ) => {}
                Err(error) => panic!("sending late offer: {error:?}"),
            }
            peer.read::<ClientFrame>().unwrap()
        });
        let result = quiesce_with_deadline(&directory, deadline, QUIESCE_HELLO_WAIT_TEST, None);
        let finished = Instant::now();
        let after_offer = manager.join().unwrap();
        fs::remove_dir_all(&directory).unwrap();

        let error = result.expect_err("an offer after the deadline must fail");
        assert!(
            matches!(
                error.downcast_ref::<ClientError>(),
                Some(ClientError::Timeout { .. })
            ),
            "{error:#}"
        );
        assert!(
            finished >= deadline,
            "client stopped after {:?} of the {budget:?} exchange",
            finished - started
        );
        assert!(after_offer.is_none(), "client sent {after_offer:?}");
    }

    fn refused(id: u64) -> Value {
        json!({"id":id,"error":{"code":"not-supported","message":"fake manager"}})
    }

    /// The CLI forms reach the manager as protocol commands: several
    /// outputs as one set, `set-assignment` with its map, precondition and
    /// wallpaper records, `set-wallpaper-audio`, `forget-output`,
    /// `set-settings` with the complete section.
    #[test]
    fn cli_forms_reach_the_manager_as_protocol_commands() {
        let assignment = json!({"output":"A","project":"/p/a","fps":24});
        let cases = [
            (
                json!({"command":"stop","outputs":["A","B"]}),
                json!({"type":"stop","outputs":["A","B"]}),
            ),
            (
                json!({"command":"start","outputs":null}),
                json!({"type":"start"}),
            ),
            (
                json!({"command":"change","outputs":null,"config":{
                    "monitors":[{"outputs":["A"],"set":{"wallpaper":"aurora","fps":null}}],
                    "power":{"idle_after":"15 min"}}}),
                json!({"type":"change",
                    "monitors":[{"outputs":["A"],"set":{"wallpaper":"aurora","fps":null}}],
                    "power":{"idle_after":"15 min"}}),
            ),
            (
                json!({"command":"forget-output","outputs":["DP-9"]}),
                json!({"type":"forget-output","outputs":["DP-9"]}),
            ),
            (
                json!({"command":"set-assignment","outputs":null,"config":{
                    "assignments":{"A":assignment},
                    "expected_assignment":{"A":null}}}),
                json!({"type":"set-assignment","assignments":{"A":assignment},
                    "expected_assignment":{"A":null}}),
            ),
            (
                json!({"command":"set-assignment","outputs":null,"config":{
                    "assignments":{"A":assignment},
                    "wallpapers":{"/p/a":{"audio":{"volume":30}}}}}),
                json!({"type":"set-assignment","assignments":{"A":assignment},
                    "wallpapers":{"/p/a":{"audio":{"volume":30}}}}),
            ),
            (
                json!({"command":"set-wallpaper-audio","outputs":null,"config":{
                    "wallpaper":"/p/a","audio":{"volume":40},"expected_audio":{"volume":26}}}),
                json!({"type":"set-wallpaper-audio","wallpaper":"/p/a","audio":{"volume":40},
                    "expected_audio":{"volume":26}}),
            ),
            (
                json!({"command":"set-settings","outputs":null,
                    "config":{"shared_processes":false}}),
                json!({"type":"set-settings","manager":{"shared_processes":false}}),
            ),
        ];
        for (index, (cli, expected)) in cases.into_iter().enumerate() {
            let directory = directory(&format!("forms-{index}"));
            let manager = fake_manager(&directory, vec![refused]);
            let result = run(Some(&directory), &cli);
            let requests = manager.join().unwrap();
            let _ = std::fs::remove_dir_all(&directory);
            assert!(result.is_err(), "the fake manager refuses: {cli}");
            assert_eq!(requests, [expected], "{cli}");
        }
    }

    /// A mistyped name is accepted, as in the file, and must not look like success.
    #[test]
    fn a_chosen_wallpaper_that_is_not_here_is_an_error() {
        let status = |absent: Value| -> Status {
            let mut output = json!({"name":"DP-1","stage":"active","enabled":true,
                "paused":{"manual":false,"automatic":false},"confirmed":null,"desired":null,
                "last_failure":null,"recovery":null,"generation":null,"connected":true,
                "wallpaper":"auorra"});
            if !absent.is_null() {
                output["absent"] = absent;
            }
            serde_json::from_value(json!({"revision":3,"durability_unknown":false,
                "previous_owner_unconfirmed":false,"last_error":null,
                "desktop_policy":{"mode":"auto"},"outputs":[output],"wallpapers":[],"settings":{},
                "installation":wlr_control::protocol::InstallationStatus::default()}))
            .unwrap()
        };
        let chosen = ["DP-1".to_owned()];
        let lost = status(json!({"code":"not-found"}));
        let error = super::told(&chosen, &[], &lost).unwrap_err().to_string();
        assert!(
            error.contains("DP-1: there is no wallpaper auorra"),
            "{error}"
        );
        assert!(!error.contains("stays"), "nothing was there: {error}");
        let base = status(json!({"code":"base-not-found","base":"12"}));
        let error = super::told(&chosen, &[], &base).unwrap_err().to_string();
        assert!(error.contains("the wallpaper 12"), "{error}");
        // Another setting of the same monitor is no choice of a wallpaper.
        assert!(super::told(&[], &[], &lost).is_ok());
        assert!(super::told(&chosen, &[], &status(Value::Null)).is_ok());
    }

    /// A refused change names every key and what to do about it.
    #[test]
    fn a_refused_change_says_how_to_correct_every_key() {
        let refusal = |code: ErrorCode, refused: Value| {
            let mut body = json!({"code":code,"message":"no"});
            if refused != json!([]) {
                body["refused"] = refused;
            }
            let body: ErrorBody = serde_json::from_value(body).unwrap();
            refused_text(&body)
        };
        let text = refusal(
            ErrorCode::ChangeRefused,
            json!([
                {"key":"monitor.DP-1.fsp","code":"unknown-key","similar":"fps"},
                {"key":"monitor.DP-9","code":"unknown-monitor"},
                {"key":"power.idle_after","code":"from-the-future"},
            ]),
        );
        assert_eq!(
            text,
            "nothing was changed (change-refused). Correct and send again:\n  \
             monitor.DP-1.fsp: there is no such key; did you mean fps?\n  \
             monitor.DP-9: this monitor has never been connected; \
             \"wallarium manager status\" lists the known ones\n  \
             power.idle_after: from-the-future"
        );
        let text = refusal(ErrorCode::ConfigInvalid, json!([]));
        assert!(text.contains("wallarium config check"), "{text}");
        let text = refusal(ErrorCode::ConfigReadOnly, json!([]));
        assert!(text.contains("read-only"), "{text}");
    }

    fn refused_text(error: &ErrorBody) -> String {
        super::refused(error, false).unwrap_err().to_string()
    }

    /// `set-settings` with single settings changes only those: the others are
    /// sent back as status reports them.
    #[test]
    fn set_settings_with_single_settings_keeps_the_others() {
        fn status(id: u64) -> Value {
            json!({"id":id,"result":{"type":"status","revision":3,
                "durability_unknown":false,"previous_owner_unconfirmed":false,
                "last_error":null,"desktop_policy":{"mode":"auto"},"outputs":[],"wallpapers":[],
                "installation":wlr_control::protocol::InstallationStatus::default(),
                "settings":{"power":{"battery":{"mode":"pause"}},"shared_processes":true,
                    "recent":{"for_s":3600}}}})
        }
        let directory = directory("shared-processes");
        let manager = fake_manager(&directory, vec![status, refused]);
        let result = run(
            Some(&directory),
            &json!({"command":"set-settings","outputs":null,
                "change":{"shared_processes":false,"recent":{"keep":12}}}),
        );
        let requests = manager.join().unwrap();
        let _ = std::fs::remove_dir_all(&directory);
        assert!(result.is_err());
        assert_eq!(requests[0], json!({"type":"status"}));
        assert_eq!(
            requests[1],
            json!({"type":"set-settings","manager":{
                "power":{"battery":{"mode":"pause"}},"shared_processes":false,
                "recent":{"keep":12,"for_s":3600}}})
        );
    }

    #[test]
    fn set_settings_config_passes_automute_to_the_manager() {
        let request = request_from_cli(&json!({
            "command":"set-settings",
            "outputs":null,
            "config":{"audio":{"automute":false}},
        }))
        .unwrap()
        .unwrap();
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({"type":"set-settings","manager":{"audio":{"automute":false}}}),
        );
    }

    #[test]
    fn malformed_settings_config_never_builds_a_request() {
        for (config, diagnostic) in [
            (json!({"audio":{"automuet":false}}), "unknown field"),
            (json!({"audio":null}), "manager.audio must be an object"),
            (json!({"audio":{"automute":null}}), "manager.audio.automute"),
            (json!({"shared_processes":null}), "manager.shared_processes"),
            (json!({"recent":null}), "manager.recent must be an object"),
            (json!({"recent":{"keep":-1}}), "manager.recent.keep"),
            (json!({"recent":{"kept":1}}), "unknown field"),
            (
                json!({"power":{"idle":{"mode":"reduce","fps":null}}}),
                "manager.power.idle.fps",
            ),
            (
                json!({"power":{"idle":{"mode":"pause","after_s":null}}}),
                "manager.power.idle.after_s",
            ),
            (
                json!({"power":{"locked":{"mode":"reduce","fps":null}}}),
                "manager.power.locked.fps",
            ),
            (
                json!({"power":{"battery":{"mode":"reduce","fps":null}}}),
                "manager.power.battery.fps",
            ),
            (json!({"power":{"idlee":{}}}), "unknown field"),
            (
                json!({"power":{"idle":{"mode":"pause","after_secs":60}}}),
                "unknown field",
            ),
            (json!({"power":null}), "manager.power must be an object"),
            (
                json!({"power":{"idle":null}}),
                "manager.power.idle must be an object",
            ),
            (Value::Null, "manager settings must be an object"),
        ] {
            let cli = json!({"command":"set-settings","outputs":null,"config":config});
            let error =
                request_from_cli(&cli).expect_err("malformed settings must fail before sending");
            assert!(
                format!("{error:#}").contains(diagnostic),
                "{cli}: {error:#}"
            );
        }
    }

    /// Before sending, the client rejects forms that the control protocol
    /// disallows, including a repeated output, `set-assignment` with an output
    /// keyed by another name or an unknown field, and a misspelt settings key.
    #[test]
    fn malformed_forms_are_refused_before_sending() {
        let assignment = |output: &str| json!({"output":output,"project":"/p/a"});
        for cli in [
            json!({"command":"stop","outputs":["A","A"]}),
            json!({"command":"set-assignment","outputs":null,
                "config":{"assignments":{"B":assignment("A")}}}),
            json!({"command":"set-assignment","outputs":null,
                "config":{"assignments":{"A":assignment("A")},"group":"desk"}}),
            json!({"command":"set-settings","outputs":null,"config":{"shared_process":false}}),
        ] {
            assert!(request_from_cli(&cli).is_err(), "{cli}");
        }
    }
}
