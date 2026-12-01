use super::*;
use wlr_platform::measurement::{ClockDomain, Fault, MonotonicStamp, SourceIdentity};

fn web_source(document_revision: u64) -> SourceIdentity {
    SourceIdentity::Web {
        instance: 1,
        epoch: 2,
        viewport_generation: 3,
        document_revision,
        property_revision: 5,
    }
}

fn state() -> MeasurementState {
    let clock = crate::measurement::Clock::synthetic(ClockDomain {
        boot_id: [1; 16],
        namespace_dev: 2,
        namespace_ino: 3,
        monotonic_offset_ns: 0,
        boottime_offset_ns: 0,
    });
    let mut state = MeasurementState::new(clock);
    state.visual = Some(wlr_platform::VisualBinding {
        connection_generation: 3,
        surface_generation: 4,
        geometry_revision: 5,
        size: SurfaceSize {
            physical: wlr_platform::PhysicalSize {
                width: 640,
                height: 480,
            },
            css_size: [640, 480],
            scale120: 120,
        },
    });
    state.source = Some(web_source(7));
    state
}

fn stamp(state: &MeasurementState, ns: u64) -> MonotonicStamp {
    // Synthetic clock values exercise only the owned cache, not native timing.
    MonotonicStamp::from_clock_monotonic_ns(state.clock.read().unwrap().domain(), ns)
}

#[test]
fn repeat_present_refreshes_actual_submission_without_counting_an_upload() {
    let mut state = state();
    state.submitted(Ok(stamp(&state, 100)));
    let first = state.submitted.unwrap();
    state.submitted(Ok(stamp(&state, 200)));
    let repeat = state.submitted.unwrap();
    assert_eq!(first.identity, repeat.identity);
    assert_eq!((first.stamp.ns(), repeat.stamp.ns()), (100, 200));
    assert_eq!(
        state.uploads, 0,
        "repeated submit cannot invent source upload"
    );
}

#[test]
fn uploaded_future_source_does_not_relabel_previous_submission() {
    let mut state = state();
    state.submitted(Ok(stamp(&state, 100)));
    let old = state.submitted.unwrap();
    let replacement = web_source(8);
    state.uploaded(Some(replacement));
    assert_eq!(state.uploads, 1);
    assert_eq!(state.submitted.unwrap().identity, old.identity);
    state.submitted(Ok(stamp(&state, 200)));
    assert_eq!(state.submitted.unwrap().identity.source, replacement);
    assert_ne!(state.submitted.unwrap().identity, old.identity);
}

#[test]
fn missing_source_counter_exhaustion_and_clock_failure_cannot_reuse_an_old_success() {
    let mut state = state();
    state.submitted(Ok(stamp(&state, 100)));
    state.submitted(Err(Fault::ClockDomain));
    assert!(state.submitted.is_none());
    state.uploaded(None);
    state.submitted(Ok(stamp(&state, 200)));
    assert!(state.submitted.is_none());
    state.uploads = u64::MAX;
    state.uploaded(Some(web_source(8)));
    assert_eq!(state.uploads, u64::MAX);
    assert_eq!(state.identity(), Err(Fault::CounterOverflow));
    state.submitted(Ok(stamp(&state, 300)));
    assert!(state.submitted.is_none());
}
