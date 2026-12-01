//! Machine-wide power policies on the settings page: an absent key shows the
//! protocol's default (`wlr_control::protocol::ManagerPower`).

use wlr_control::protocol::{IdlePolicy, ManagerPower, PowerPolicy};

use super::{GlobalFields, global_fields_of, global_power_from, policy_code};

/// Regression: with no `locked` in status the page showed "Keep" (off),
/// while the manager pauses a locked session by default.
#[test]
fn absent_locked_shows_pause() {
    let fields = global_fields_of(&ManagerPower::default());
    assert_eq!(fields.locked, policy_code(&ManagerPower::DEFAULT_LOCKED));
    assert_eq!(fields.locked.0, 2, "pause");
}

#[test]
fn absent_keys_show_the_protocol_defaults() {
    let fields = global_fields_of(&ManagerPower::default());
    assert_eq!(
        fields.idle,
        policy_code(&ManagerPower::DEFAULT_IDLE.policy())
    );
    assert_eq!(
        fields.idle_after,
        i32::try_from(IdlePolicy::DEFAULT_AFTER_S).unwrap()
    );
    assert_eq!(fields.battery, policy_code(&ManagerPower::DEFAULT_BATTERY));
    // A present idle without `after_s` shows the default delay too.
    let power = ManagerPower {
        idle: Some(IdlePolicy {
            after_s: None,
            ..ManagerPower::DEFAULT_IDLE
        }),
        ..ManagerPower::default()
    };
    assert_eq!(
        global_fields_of(&power).idle_after,
        i32::try_from(IdlePolicy::DEFAULT_AFTER_S).unwrap()
    );
}

#[test]
fn idle_delay_and_reduce_cap_are_clamped_to_the_protocol_ranges() {
    let fields = |after: i32, fps: f32| GlobalFields {
        idle: (1, fps),
        idle_after: after,
        locked: (0, 15.0),
        battery: (0, 15.0),
    };
    let low = global_power_from(&fields(1, 0.0));
    let idle = low.idle.unwrap();
    assert_eq!(idle.after_s, Some(*IdlePolicy::AFTER_S_RANGE.start()));
    assert_eq!(idle.fps, Some(*wlr_control::protocol::FPS_RANGE.start()));
    let high = global_power_from(&fields(i32::MAX, 1e6));
    let idle = high.idle.unwrap();
    assert_eq!(idle.after_s, Some(*IdlePolicy::AFTER_S_RANGE.end()));
    assert_eq!(idle.fps, Some(wlr_control::protocol::MAX_FPS));
    assert_eq!(
        global_power_from(&fields(-5, 15.0)).idle.unwrap().after_s,
        Some(IdlePolicy::DEFAULT_AFTER_S)
    );
    assert_eq!(high.locked, Some(PowerPolicy::OFF));
}
