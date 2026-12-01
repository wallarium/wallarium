//! The worker's own file budget against what it may inherit; the cap
//! arithmetic itself is tested in `wlr_process::limits`.
use super::{FILE_BYTES, LIVE_PROFILE, SNAPSHOT_PROFILE};
use wlr_process::limits::Resource;
use wlr_process::limits::{Inherited, cap_inherited};

#[test]
fn worker_owns_64mib_even_with_infinite_or_gpu_sized_inheritance() {
    assert_eq!(FILE_BYTES, 67_108_864);
    for (soft, hard) in [(None, None), (Some(1_073_741_824), Some(1_073_741_824))] {
        assert_eq!(
            cap_inherited(FILE_BYTES, Inherited { soft, hard }),
            67_108_864
        );
    }
}

#[test]
fn lower_soft_hard_and_zero_limits_are_never_raised() {
    for (soft, hard, expected) in [
        (Some(1_048_576), Some(1_073_741_824), 1_048_576),
        (Some(1_048_576), Some(1_048_576), 1_048_576),
        (Some(1_048_576), None, 1_048_576),
        (None, Some(1_048_576), 1_048_576),
        (Some(0), None, 0),
        (Some(0), Some(1_048_576), 0),
        (None, Some(0), 0),
    ] {
        assert_eq!(
            cap_inherited(FILE_BYTES, Inherited { soft, hard }),
            expected
        );
    }
}

#[test]
fn core_files_are_disabled_for_all_inherited_budgets() {
    for (soft, hard) in [
        (None, None),
        (Some(1_073_741_824), None),
        (Some(0), Some(0)),
    ] {
        assert_eq!(cap_inherited(0, Inherited { soft, hard }), 0);
    }
}

/// The script profiles are exactly these budgets: all four entry points take
/// one of the two, the supervisor applies it before exec and the child again.
#[test]
fn script_profiles_are_exactly_the_chosen_budgets() {
    #[cfg(not(target_vendor = "apple"))]
    let address_space = [(Resource::AddressSpace, 1 << 30)];
    #[cfg(target_vendor = "apple")]
    let address_space: [(Resource, u64); 0] = [];
    let live = [
        &address_space[..],
        &[
            (Resource::FileSize, 64 << 20),
            (Resource::CoreSize, 0),
            (Resource::OpenFiles, 64),
        ],
    ]
    .concat();
    let snapshot = [
        &address_space[..],
        &[
            (Resource::CpuSeconds, 60),
            (Resource::FileSize, 64 << 20),
            (Resource::CoreSize, 0),
            (Resource::OpenFiles, 64),
        ],
    ]
    .concat();
    let (live_profile, snapshot_profile) = (LIVE_PROFILE, SNAPSHOT_PROFILE);
    assert_eq!(live_profile.limits, live.as_slice());
    assert_eq!(snapshot_profile.limits, snapshot.as_slice());
    #[cfg(target_os = "linux")]
    assert!(live_profile.no_new_privs && snapshot_profile.no_new_privs);
}
