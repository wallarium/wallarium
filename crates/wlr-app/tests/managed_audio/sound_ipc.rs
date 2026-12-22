use super::*;
use wlr_script::SoundPlayState;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "fedcba9876543210fedcba9876543210";

fn state(state: SoundPlayState, starts: u32) -> SoundState {
    SoundState {
        state,
        volume: 0.5,
        starts,
    }
}

#[test]
fn update_and_end_report_round_trip_and_bind_the_endpoint() {
    let identity = Identity::new(3, TOKEN).unwrap();
    let update = LayerUpdate {
        layer: 754,
        state: state(SoundPlayState::Paused, 2),
    };
    let bytes = encode_update(identity, &update).unwrap();
    assert_eq!(parse_update(&bytes, identity).unwrap(), Some(update));
    assert!(parse_update(&bytes, Identity::new(3, OTHER).unwrap()).is_err());
    assert!(parse_update(&bytes, Identity::new(4, TOKEN).unwrap()).is_err());
    assert!(
        parse_ended(&bytes, identity).is_err(),
        "an update is not an end report"
    );

    let bytes = encode_ended(identity, &[(178, 1), (690, 4)]).unwrap();
    assert_eq!(
        parse_ended(&bytes, identity).unwrap(),
        Some(vec![(178, 1), (690, 4)])
    );
    // A clock snapshot is neither.
    let clock = br#"{"schema":1,"request":3,"endpoint":"0123456789abcdef0123456789abcdef","ordinal":1,"cut":null,"clock":null,"draining":null,"ended":null}"#;
    assert_eq!(parse_ended(clock, identity).unwrap(), None);
    assert_eq!(parse_update(clock, identity).unwrap(), None);
}

#[test]
fn out_of_range_volume_is_rejected() {
    let identity = Identity::new(3, TOKEN).unwrap();
    let mut loud = state(SoundPlayState::Playing, 0);
    loud.volume = 5.;
    let bytes = encode_update(
        identity,
        &LayerUpdate {
            layer: 1,
            state: loud,
        },
    )
    .unwrap();
    assert!(parse_update(&bytes, identity).is_err());
}

/// A worker control hosting the sound of request 3 on `worker`'s endpoint.
fn hosted(worker: UnixDatagram) -> crate::manager::WorkerControl {
    let (control, _events) = crate::manager::WorkerControl::for_test(crate::manager::Ticket {
        request: 3,
        connection: 0,
    });
    control.set_controller_audio(true);
    control
        .attach_hosted_sound(worker, Identity::new(3, TOKEN).unwrap())
        .unwrap();
    control
}

fn received(actor: &UnixDatagram) -> Option<LayerUpdate> {
    let mut bytes = [0_u8; MAX_PACKET + 1];
    let count = actor.recv(&mut bytes).ok()?;
    parse_update(&bytes[..count], Identity::new(3, TOKEN).unwrap()).unwrap()
}

#[test]
fn control_sends_latest_states_and_reports_each_end_once() {
    let (worker, actor) = UnixDatagram::pair().unwrap();
    actor.set_nonblocking(true).unwrap();
    let process = hosted(worker);
    let link = process.sound_link().unwrap();
    let mut control = ManagedSoundControl::new(process.clone());
    control.apply(
        178,
        &state(SoundPlayState::Playing, 1),
        &[SoundCommand::Play],
    );
    assert_eq!(
        received(&actor),
        Some(LayerUpdate {
            layer: 178,
            state: state(SoundPlayState::Playing, 1)
        })
    );
    assert!(control.take_ended().is_empty());
    link.store_ended(vec![(178, 1)]);
    assert_eq!(control.take_ended(), [(178, 1)]);
    // The actor re-sends its table; an end is delivered once.
    link.store_ended(vec![(178, 1)]);
    assert!(control.take_ended().is_empty());
    link.store_ended(vec![(178, 2)]);
    assert_eq!(control.take_ended(), [(178, 2)]);
    drop(link);
    assert!(process.release_hosted_sound().unwrap());
}

/// The script control owns no endpoint: releasing the hosted sound (parking)
/// closes it for good, states wait while none is hosted, and the next hosted
/// sound (a show) gets them.
#[test]
fn script_control_follows_the_hosted_sound_across_release_and_attach() {
    let (worker, actor) = UnixDatagram::pair().unwrap();
    actor.set_nonblocking(true).unwrap();
    let process = hosted(worker);
    let mut control = ManagedSoundControl::new(process.clone());
    control.apply(1, &state(SoundPlayState::Playing, 1), &[SoundCommand::Play]);
    assert!(received(&actor).is_some());

    assert!(process.release_hosted_sound().unwrap());
    assert!(
        actor.send(b"x").is_err(),
        "the released endpoint stayed open in the script control"
    );
    control.apply(1, &state(SoundPlayState::Paused, 1), &[SoundCommand::Pause]);
    assert!(control.take_ended().is_empty());

    let (worker, next) = UnixDatagram::pair().unwrap();
    next.set_nonblocking(true).unwrap();
    process
        .attach_hosted_sound(worker, Identity::new(3, TOKEN).unwrap())
        .unwrap();
    control.apply(2, &state(SoundPlayState::Playing, 1), &[SoundCommand::Play]);
    let mut layers = [received(&next), received(&next)].map(|update| update.unwrap().layer);
    layers.sort_unstable();
    assert_eq!(layers, [1, 2], "the waiting state and the new one");
    assert!(process.release_hosted_sound().unwrap());
}

/// A shown process gets a new actor, which starts from the authored states:
/// it receives every script state again, also those the old one had, and its
/// own ends count anew.
#[test]
fn a_new_hosted_sound_receives_the_delivered_states_again() {
    let (worker, actor) = UnixDatagram::pair().unwrap();
    actor.set_nonblocking(true).unwrap();
    let process = hosted(worker);
    let mut control = ManagedSoundControl::new(process.clone());
    let playing = state(SoundPlayState::Playing, 1);
    control.apply(1, &playing, &[SoundCommand::Play]);
    assert!(received(&actor).is_some());
    process.sound_link().unwrap().store_ended(vec![(1, 1)]);
    assert_eq!(control.take_ended(), [(1, 1)]);
    assert!(process.release_hosted_sound().unwrap());

    let (worker, next) = UnixDatagram::pair().unwrap();
    next.set_nonblocking(true).unwrap();
    process
        .attach_hosted_sound(worker, Identity::new(3, TOKEN).unwrap())
        .unwrap();
    assert!(control.take_ended().is_empty());
    assert_eq!(
        received(&next),
        Some(LayerUpdate {
            layer: 1,
            state: playing
        })
    );
    process.sound_link().unwrap().store_ended(vec![(1, 1)]);
    assert!(
        control.take_ended().is_empty(),
        "an end the sound resumed from is not a new one"
    );
    process.sound_link().unwrap().store_ended(vec![(1, 2)]);
    assert_eq!(control.take_ended(), [(1, 2)]);
    assert!(process.release_hosted_sound().unwrap());
}
