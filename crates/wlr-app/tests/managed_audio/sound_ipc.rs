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

#[test]
fn control_sends_latest_states_and_reports_each_end_once() {
    let identity = Identity::new(3, TOKEN).unwrap();
    let (worker, actor) = UnixDatagram::pair().unwrap();
    actor.set_nonblocking(true).unwrap();
    let link = Arc::new(WorkerLink::new(worker, identity).unwrap());
    let mut control = ManagedSoundControl::new(Arc::clone(&link));
    control.apply(
        178,
        &state(SoundPlayState::Playing, 1),
        &[SoundCommand::Play],
    );
    let mut bytes = [0_u8; MAX_PACKET + 1];
    let count = actor.recv(&mut bytes).unwrap();
    assert_eq!(
        parse_update(&bytes[..count], identity).unwrap(),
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
}
