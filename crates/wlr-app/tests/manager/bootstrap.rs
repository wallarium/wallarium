//! CPU-only bootstrap lifecycle controls; no renderer or native audio starts.
use super::*;
use std::os::unix::net::UnixDatagram;

fn exercise(run: impl FnOnce(&WorkerControl) -> Result<()>) -> (Result<()>, Value) {
    let (stream, peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let result = run_worker(
        stream,
        Ticket {
            request: 7,
            connection: 8,
        },
        wlr_platform::StopToken::default(),
        true,
        true,
        run,
    );
    // run_worker returned only after the actual control thread flushed and
    // joined; EOF independently verifies that it released its socket owner.
    let mut bytes = Vec::new();
    peer.take(4097).read_to_end(&mut bytes).unwrap();
    assert!(bytes.len() <= 4096 && bytes.ends_with(b"\n"));
    let event: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(event["event"], "retired");
    assert_eq!(event["request"], 7);
    assert_eq!(event["connection"], 8);
    assert_eq!(event["clean"], true);
    (result, event)
}

#[test]
fn worker_starts_with_the_managers_desktop_mute() {
    let (result, _) = exercise(|control| {
        assert!(control.desktop_muted());
        assert!(!control.desktop_paused());
        Ok(())
    });
    result.unwrap();
}

#[test]
fn bootstrap_failure_is_bounded_and_reported_before_control_owner_joins() {
    let (result, event) = exercise(|control| {
        assert!(control.controller_audio());
        bail!("injected bootstrap: {}", "x".repeat(3000))
    });
    assert!(result.is_err());
    assert_eq!(event["ok"], false);
    let error = event["error"].as_str().unwrap();
    assert!(error.starts_with("injected bootstrap: "));
    assert_eq!(error.len(), 1024);
}

#[test]
fn partial_clock_reader_is_joined_and_socket_released_on_bootstrap_failure() {
    let (socket, peer) = UnixDatagram::pair().unwrap();
    let (result, event) = exercise(|control| {
        let identity =
            crate::managed_audio::ipc::Identity::new(7, "0123456789abcdef0123456789abcdef")?;
        let _reader =
            crate::manager::audio_clock_reader::Reader::spawn(socket, identity, control.clone())?;
        bail!("injected failure after clock reader creation")
    });
    assert!(result.is_err());
    assert_eq!(event["ok"], false);
    assert_eq!(
        event["error"],
        "injected failure after clock reader creation"
    );
    assert!(peer.send(b"x").is_err(), "owned reader endpoint leaked");
}

#[test]
fn successful_clock_reader_completion_keeps_clean_retirement_and_joins() {
    let (socket, peer) = UnixDatagram::pair().unwrap();
    let (result, event) = exercise(|control| {
        let identity =
            crate::managed_audio::ipc::Identity::new(7, "0123456789abcdef0123456789abcdef")?;
        crate::manager::audio_clock_reader::Reader::spawn(socket, identity, control.clone())?
            .finish()
    });
    result.unwrap();
    assert_eq!(event["ok"], true);
    assert_eq!(event["error"], Value::Null);
    assert!(peer.send(b"x").is_err(), "completed reader endpoint leaked");
}

/// `wallpaper-sound` changes the volume and mute the process plays at,
/// next to desktop mute (decision `audio/sound-belongs-to-wallpaper`).
#[test]
fn wallpaper_sound_command_changes_the_process_playback() {
    let (control, _events) = WorkerControl::channel(
        Ticket {
            request: 7,
            connection: 8,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    control.init_wallpaper_sound(40, true);
    assert!(control.playback_muted());
    assert_eq!(control.wallpaper_gain(), 0.4);
    let sound = |sound: Value| json!({"command":"wallpaper-sound","sequence":1,"confirmation":1,"sound":sound});
    control
        .command_for_test(&sound(json!({"volume":70,"mute":false})))
        .unwrap();
    assert!(!control.playback_muted());
    assert_eq!(control.wallpaper_gain(), 0.7);
    for invalid in [
        json!({"volume":0,"mute":false}),
        json!({"volume":101,"mute":false}),
        json!({"volume":50}),
        json!({"volume":50,"mute":false,"sink":"x"}),
    ] {
        assert!(
            control.command_for_test(&sound(invalid.clone())).is_err(),
            "{invalid}"
        );
    }
    assert_eq!(control.wallpaper_gain(), 0.7);
}
