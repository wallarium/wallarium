//! Bounded helper to retire one owned input or a verified test-owned playback connection.
use libpulse_binding::{
    callbacks::ListResult,
    context::{Context, FlagSet, State},
    mainloop::standard::{IterateResult, Mainloop},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
const GROUP: &str = "wallarium.group";
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Input,
    Client,
}
struct ExpectedClient {
    pid: u32,
    group: String,
}
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<(Action, u32), String> {
    let mut args = args.into_iter();
    let first = args.next().ok_or("one exact sink-input index required")?;
    let (action, index) = if first == "--kill-client" {
        (
            Action::Client,
            args.next()
                .ok_or("--kill-client requires exact sink-input index")?,
        )
    } else {
        (Action::Input, first)
    };
    let index: u32 = index.parse().map_err(|_| "invalid sink-input index")?;
    if args.next().is_some() || index == u32::MAX {
        return Err("one valid sink-input index required".into());
    }
    Ok((action, index))
}
fn expected_client(pid: &str, group: String) -> Result<ExpectedClient, String> {
    let pid: u32 = pid
        .parse()
        .map_err(|_| "WLR_AUDIO_EXPECT_PID requires exact u32 PID")?;
    if pid < 2 || pid == std::process::id() {
        return Err("refuse invalid or helper-owned expected PID".into());
    }
    if group.is_empty()
        || group.len() > 128
        || !group
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
    {
        return Err("WLR_AUDIO_EXPECT_GROUP requires validated group token".into());
    }
    Ok(ExpectedClient { pid, group })
}
fn bytes(value: &str) -> Vec<u8> {
    let mut bytes = value.as_bytes().to_vec();
    bytes.push(0);
    bytes
}
fn wait(
    mainloop: &mut Mainloop,
    deadline: Instant,
    ready: impl Fn() -> bool,
) -> Result<(), String> {
    while !ready() {
        if Instant::now() >= deadline {
            return Err("owned-input helper exceeded three-second deadline".into());
        }
        if !matches!(mainloop.iterate(false), IterateResult::Success(_)) {
            return Err("Pulse mainloop failed".into());
        }
        thread::sleep(Duration::from_millis(1));
    }
    if Instant::now() >= deadline {
        return Err("owned-input helper exceeded three-second deadline".into());
    }
    Ok(())
}
fn completed(done: &AtomicU32) -> Result<(), String> {
    if done.load(Ordering::Acquire) == 1 {
        Ok(())
    } else {
        Err("native ownership/absence query failed".into())
    }
}
fn verify_client(
    context: &Context,
    mainloop: &mut Mainloop,
    deadline: Instant,
    client: u32,
    sink: u32,
    input: u32,
    expected: &ExpectedClient,
) -> Result<(), String> {
    let done = Arc::new(AtomicU32::new(0));
    let valid = Arc::new(AtomicBool::new(false));
    let valid_pid = Arc::clone(&valid);
    let query_done = Arc::clone(&done);
    let pid = bytes(&expected.pid.to_string());
    let query = context
        .introspect()
        .get_client_info(client, move |info| match info {
            ListResult::Item(info) => valid_pid.store(
                info.index == client
                    && info.proplist.get("application.process.id") == Some(pid.as_slice()),
                Ordering::Release,
            ),
            ListResult::End => {
                let _ = query_done.compare_exchange(0, 1, Ordering::Release, Ordering::Relaxed);
            }
            ListResult::Error => query_done.store(2, Ordering::Release),
        });
    wait(mainloop, deadline, || done.load(Ordering::Acquire) != 0)?;
    drop(query);
    completed(&done)?;
    if !valid.load(Ordering::Acquire) {
        return Err("native client PID does not match explicitly expected test process".into());
    }

    done.store(0, Ordering::Release);
    valid.store(false, Ordering::Release);
    let foreign = Arc::new(AtomicBool::new(false));
    let foreign_input = Arc::clone(&foreign);
    let own_input = Arc::clone(&valid);
    let query_done = Arc::clone(&done);
    let group = bytes(&expected.group);
    let query = context
        .introspect()
        .get_sink_input_info_list(move |info| match info {
            ListResult::Item(info) => {
                if info.client == Some(client) {
                    if info.sink != sink || info.proplist.get(GROUP) != Some(group.as_slice()) {
                        foreign_input.store(true, Ordering::Release);
                    }
                    if info.index == input {
                        own_input.store(true, Ordering::Release);
                    }
                }
            }
            ListResult::End => {
                let _ = query_done.compare_exchange(0, 1, Ordering::Release, Ordering::Relaxed);
            }
            ListResult::Error => query_done.store(2, Ordering::Release),
        });
    wait(mainloop, deadline, || done.load(Ordering::Acquire) != 0)?;
    drop(query);
    completed(&done)?;
    if foreign.load(Ordering::Acquire) || !valid.load(Ordering::Acquire) {
        return Err("client has foreign input or expected owned input disappeared".into());
    }

    done.store(0, Ordering::Release);
    let source_output = Arc::clone(&foreign);
    let query_done = Arc::clone(&done);
    let query = context
        .introspect()
        .get_source_output_info_list(move |info| match info {
            ListResult::Item(info) => {
                if info.client == Some(client) {
                    source_output.store(true, Ordering::Release);
                }
            }
            ListResult::End => {
                let _ = query_done.compare_exchange(0, 1, Ordering::Release, Ordering::Relaxed);
            }
            ListResult::Error => query_done.store(2, Ordering::Release),
        });
    wait(mainloop, deadline, || done.load(Ordering::Acquire) != 0)?;
    drop(query);
    completed(&done)?;
    if foreign.load(Ordering::Acquire) {
        return Err("refuse a client with any recording/source-output stream".into());
    }
    Ok(())
}
fn verify_absent(
    context: &Context,
    mainloop: &mut Mainloop,
    deadline: Instant,
    input: u32,
    client: Option<u32>,
) -> Result<(), String> {
    let done = Arc::new(AtomicU32::new(0));
    let present = Arc::new(AtomicBool::new(false));
    let input_present = Arc::clone(&present);
    let query_done = Arc::clone(&done);
    let query = context
        .introspect()
        .get_sink_input_info_list(move |info| match info {
            ListResult::Item(info) => {
                if info.index == input || client.is_some_and(|client| info.client == Some(client)) {
                    input_present.store(true, Ordering::Release);
                }
            }
            ListResult::End => {
                let _ = query_done.compare_exchange(0, 1, Ordering::Release, Ordering::Relaxed);
            }
            ListResult::Error => query_done.store(2, Ordering::Release),
        });
    wait(mainloop, deadline, || done.load(Ordering::Acquire) != 0)?;
    drop(query);
    completed(&done)?;
    if present.load(Ordering::Acquire) {
        return Err("retired input/client inputs remain present".into());
    }
    if let Some(client) = client {
        done.store(0, Ordering::Release);
        let client_present = Arc::clone(&present);
        let query_done = Arc::clone(&done);
        let query = context
            .introspect()
            .get_client_info_list(move |info| match info {
                ListResult::Item(info) => {
                    if info.index == client {
                        client_present.store(true, Ordering::Release);
                    }
                }
                ListResult::End => {
                    let _ = query_done.compare_exchange(0, 1, Ordering::Release, Ordering::Relaxed);
                }
                ListResult::Error => query_done.store(2, Ordering::Release),
            });
        wait(mainloop, deadline, || done.load(Ordering::Acquire) != 0)?;
        drop(query);
        completed(&done)?;
        if present.load(Ordering::Acquire) {
            return Err("retired client remains present".into());
        }
    }
    Ok(())
}
fn run() -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(3);
    let (action, index) = parse_args(std::env::args().skip(1))?;
    let sink_name =
        std::env::var("WLR_AUDIO_TEST_SINK").map_err(|_| "WLR_AUDIO_TEST_SINK required")?;
    if !sink_name.starts_with("wlr_audio_test_")
        || sink_name.len() > 256
        || !sink_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
    {
        return Err("explicit owned test sink name required".into());
    }
    let expected = if action == Action::Client {
        Some(expected_client(
            &std::env::var("WLR_AUDIO_EXPECT_PID").map_err(|_| "WLR_AUDIO_EXPECT_PID required")?,
            std::env::var("WLR_AUDIO_EXPECT_GROUP")
                .map_err(|_| "WLR_AUDIO_EXPECT_GROUP required")?,
        )?)
    } else {
        None
    };
    let mut mainloop = Mainloop::new().ok_or("allocating Pulse mainloop")?;
    let mut context =
        Context::new(&mainloop, "wlr-audio-owned-input-test").ok_or("allocating Pulse context")?;
    context
        .connect(None, FlagSet::NOAUTOSPAWN, None)
        .map_err(|e| format!("{e}"))?;
    wait(&mut mainloop, deadline, || {
        matches!(
            context.get_state(),
            State::Ready | State::Failed | State::Terminated
        )
    })?;
    if context.get_state() != State::Ready {
        return Err("Pulse context unavailable".into());
    }

    let sink = Arc::new(AtomicU32::new(u32::MAX));
    let done = Arc::new(AtomicU32::new(0));
    let sink_result = Arc::clone(&sink);
    let sink_done = Arc::clone(&done);
    let expected_name = sink_name.clone();
    let query = context
        .introspect()
        .get_sink_info_by_name(&sink_name, move |info| match info {
            ListResult::Item(info) => {
                if info.name.as_deref() == Some(expected_name.as_str()) {
                    sink_result.store(info.index, Ordering::Release);
                }
            }
            ListResult::End => {
                let _ = sink_done.compare_exchange(0, 1, Ordering::Release, Ordering::Relaxed);
            }
            ListResult::Error => sink_done.store(2, Ordering::Release),
        });
    wait(&mut mainloop, deadline, || {
        done.load(Ordering::Acquire) != 0
    })?;
    drop(query);
    completed(&done)?;
    let expected_sink = sink.load(Ordering::Acquire);
    if expected_sink == u32::MAX {
        return Err("owned sink lookup failed".into());
    }

    let member = Arc::new(AtomicBool::new(false));
    let client = Arc::new(AtomicU32::new(u32::MAX));
    done.store(0, Ordering::Release);
    let input_member = Arc::clone(&member);
    let input_client = Arc::clone(&client);
    let input_done = Arc::clone(&done);
    let group = expected.as_ref().map(|expected| bytes(&expected.group));
    let query = context
        .introspect()
        .get_sink_input_info(index, move |info| match info {
            ListResult::Item(info) => {
                input_member.store(
                    info.index == index
                        && info.sink == expected_sink
                        && group
                            .as_ref()
                            .is_none_or(|group| info.proplist.get(GROUP) == Some(group.as_slice())),
                    Ordering::Release,
                );
                input_client.store(info.client.unwrap_or(u32::MAX), Ordering::Release);
            }
            ListResult::End => {
                let _ = input_done.compare_exchange(0, 1, Ordering::Release, Ordering::Relaxed);
            }
            ListResult::Error => input_done.store(2, Ordering::Release),
        });
    wait(&mut mainloop, deadline, || {
        done.load(Ordering::Acquire) != 0
    })?;
    drop(query);
    completed(&done)?;
    if !member.load(Ordering::Acquire) {
        return Err("input is absent or does not match owned sink/group".into());
    }
    let client = client.load(Ordering::Acquire);
    if let Some(expected) = &expected {
        if client == u32::MAX {
            return Err("owned input has no native client".into());
        }
        verify_client(
            &context,
            &mut mainloop,
            deadline,
            client,
            expected_sink,
            index,
            expected,
        )?;
    }

    done.store(0, Ordering::Release);
    let killed = Arc::clone(&done);
    let operation = if expected.is_some() {
        context.introspect().kill_client(client, move |success| {
            killed.store(if success { 1 } else { 2 }, Ordering::Release)
        })
    } else {
        context.introspect().kill_sink_input(index, move |success| {
            killed.store(if success { 1 } else { 2 }, Ordering::Release)
        })
    };
    wait(&mut mainloop, deadline, || {
        done.load(Ordering::Acquire) != 0
    })?;
    drop(operation);
    completed(&done)?;
    verify_absent(
        &context,
        &mut mainloop,
        deadline,
        index,
        expected.as_ref().map(|_| client),
    )?;
    context.disconnect();
    if let Some(expected) = expected {
        println!(
            "retired owned client {client}; pid={}; group={}; old_sink_input={index}; sink={sink_name}; sink_index={expected_sink}; input/client absence verified",
            expected.pid, expected.group
        );
    } else {
        println!(
            "retired owned sink-input {index}; sink={sink_name}; sink_index={expected_sink}; absence verified"
        );
    }
    Ok(())
}
fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_ambiguous_arguments_and_untrusted_identity_without_native_work() {
        let args = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(parse_args(args(&["17"])).unwrap(), (Action::Input, 17));
        assert_eq!(
            parse_args(args(&["--kill-client", "17"])).unwrap(),
            (Action::Client, 17)
        );
        for values in [
            vec![],
            vec!["--kill-client"],
            vec!["--kill-client", "-1"],
            vec!["17", "18"],
            vec!["4294967295"],
        ] {
            assert!(parse_args(args(&values)).is_err());
        }
        assert!(expected_client("0", "owned".into()).is_err());
        assert!(expected_client("1", "owned".into()).is_err());
        assert!(expected_client(&std::process::id().to_string(), "owned".into()).is_err());
        for group in ["", "raw/path", "two groups", "abc\0def", "русский"] {
            assert!(expected_client("2", group.into()).is_err());
        }
        assert!(expected_client("2", "a".repeat(129)).is_err());
        assert_eq!(expected_client("2", "owned-1:group".into()).unwrap().pid, 2);
    }
}
