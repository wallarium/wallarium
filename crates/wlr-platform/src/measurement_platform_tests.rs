//! CPU-only controls for the production measurement adapter, without Wayland/GPU.
use super::*;
use crate::measurement::{ClockDomain, ProbeConfig, ProbeSchedule, ReadBracket, SourceIdentity};
use std::os::unix::net::UnixDatagram;

fn stamp(ns: u64) -> MonotonicStamp {
    MonotonicStamp::from_clock_monotonic_ns(
        ClockDomain {
            boot_id: [1; 16],
            namespace_dev: 1,
            namespace_ino: 2,
            monotonic_offset_ns: 0,
            boottime_offset_ns: 0,
        },
        ns,
    )
}

fn binding() -> VisualBinding {
    VisualBinding {
        connection_generation: 1,
        surface_generation: 1,
        geometry_revision: 1,
        size: SurfaceSize {
            physical: PhysicalSize {
                width: 32,
                height: 24,
            },
            css_size: [32, 24],
            scale120: 120,
        },
    }
}

fn identity() -> MeasurementIdentity {
    MeasurementIdentity {
        visual: binding(),
        renderer_generation: 1,
        source: SourceIdentity::Scene {
            session: 1,
            revision: 1,
        },
    }
}

fn session() -> MeasurementSession {
    let (socket, _peer) = UnixDatagram::pair().unwrap();
    MeasurementSession::new(
        Probe::new(
            ProbeConfig::new(
                1,
                ProbeSchedule {
                    earliest_start: stamp(0),
                    deadline: stamp(130_000_000_000),
                    max_capture_span: Duration::from_secs(125),
                    max_fps: 60,
                },
            )
            .unwrap(),
        )
        .unwrap(),
        Control::new(socket).unwrap(),
    )
}

struct FakePresenter(Option<MeasurementSubmission>);
impl Presenter for FakePresenter {
    type Error = std::io::Error;
    fn resize(&mut self, _size: SurfaceSize) -> Result<(), Self::Error> {
        Ok(())
    }
    fn present(&mut self, _elapsed: Duration) -> Result<PresentOutcome, Self::Error> {
        Ok(PresentOutcome::Presented)
    }
    fn measurement_submission(&self) -> Option<MeasurementSubmission> {
        self.0
    }
}

#[test]
fn endpoint_preserves_loop_counters_but_allows_source_owned_uploads() {
    let native = NativeCounters {
        attempts: 5,
        successful_submissions: 3,
        updates: 8,
        source_uploads: 0,
    };
    let mut actual = native;
    actual.source_uploads = 17;
    let endpoint = CapturedEndpoint::new(
        ReadBracket::new(stamp(1), stamp(2)).unwrap(),
        identity(),
        actual,
    );
    assert_eq!(
        validate_measurement_endpoint(&endpoint, native, Some(binding())),
        Ok(())
    );
    let mut mismatched = native;
    mismatched.attempts += 1;
    assert_eq!(
        validate_measurement_endpoint(&endpoint, mismatched, Some(binding())),
        Err(Fault::CountMismatch)
    );
    let mut changed = binding();
    changed.geometry_revision += 1;
    assert_eq!(
        validate_measurement_endpoint(&endpoint, native, Some(changed)),
        Err(Fault::IdentityChanged)
    );
}

#[test]
fn counter_overflow_is_sticky_evidence_failure_without_wrapping() {
    let mut session = session();
    session.counters.attempts = u64::MAX;
    let mut clock = || Ok(stamp(3));
    MeasurementRun {
        session: &mut session,
        clock: &mut clock,
    }
    .increment(|c| &mut c.attempts);
    assert_eq!(session.counters.attempts, u64::MAX);
    let packet = session.finish(Some(stamp(4)));
    assert_eq!(packet.loss().first_fault, Some(Fault::CounterOverflow));
}

#[test]
fn future_or_stale_submission_invalidates_without_product_error() {
    for stale in [false, true] {
        let mut session = session();
        let mut record = MeasurementSubmission {
            stamp: stamp(4),
            identity: identity(),
        };
        if stale {
            record.identity.visual.surface_generation += 1;
            record.stamp = stamp(2);
        }
        let renderer = FakePresenter(Some(record));
        let mut clock = || Ok(stamp(3));
        MeasurementRun {
            session: &mut session,
            clock: &mut clock,
        }
        .submitted(
            &renderer,
            Some(binding()),
            ReadBracket::new(stamp(1), stamp(3)),
        );
        assert_eq!(session.counters.successful_submissions, 1);
        let packet = session.finish(None);
        assert_eq!(
            packet.loss().first_fault,
            Some(if stale {
                Fault::IdentityChanged
            } else {
                Fault::TimeOrder
            })
        );
    }
}

#[test]
fn caller_stamp_cannot_certify_retirement_without_successful_run() {
    let packet = session().finish(Some(stamp(130_000_000_000)));
    assert!(packet.retired_at().is_none());
    assert_eq!(
        packet.loss().first_fault,
        Some(Fault::RetirementUnconfirmed)
    );
}

#[test]
fn cached_submission_must_belong_to_current_present_call() {
    let bracket = ReadBracket::new(stamp(3), stamp(5)).unwrap();
    assert_eq!(
        validate_submission_stamp(stamp(2), bracket),
        Err(Fault::TimeOrder)
    );
    for ns in [3, 4, 5] {
        assert_eq!(validate_submission_stamp(stamp(ns), bracket), Ok(()));
    }
    assert_eq!(
        validate_submission_stamp(stamp(6), bracket),
        Err(Fault::TimeOrder)
    );
    let mut domain = stamp(4).domain();
    domain.namespace_ino += 1;
    assert_eq!(
        validate_submission_stamp(MonotonicStamp::from_clock_monotonic_ns(domain, 4), bracket),
        Err(Fault::ClockDomain)
    );

    let mut session = session();
    let mut clock = || Ok(stamp(5));
    let renderer = FakePresenter(Some(MeasurementSubmission {
        stamp: stamp(2),
        identity: identity(),
    }));
    MeasurementRun {
        session: &mut session,
        clock: &mut clock,
    }
    .submitted(&renderer, Some(binding()), Ok(bracket));
    assert_eq!(session.probe.loss().first_fault, Some(Fault::TimeOrder));
}

#[test]
fn current_submission_inside_bracket_passes_adapter() {
    let mut session = session();
    let mut clock = || Ok(stamp(5));
    let renderer = FakePresenter(Some(MeasurementSubmission {
        stamp: stamp(4),
        identity: identity(),
    }));
    MeasurementRun {
        session: &mut session,
        clock: &mut clock,
    }
    .submitted(
        &renderer,
        Some(binding()),
        ReadBracket::new(stamp(3), stamp(5)),
    );
    assert_eq!(session.probe.loss().first_fault, None);
    assert_eq!(session.counters.successful_submissions, 1);
}
