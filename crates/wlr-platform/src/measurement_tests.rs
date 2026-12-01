use super::*;
use crate::{PhysicalSize, SurfaceSize};

const NS: u64 = 1_000_000_000;
const NONCE: u64 = 73;

fn domain() -> ClockDomain {
    ClockDomain {
        boot_id: [9; 16],
        namespace_dev: 4,
        namespace_ino: 12,
        monotonic_offset_ns: 0,
        boottime_offset_ns: 0,
    }
}

fn stamp(ns: u64) -> MonotonicStamp {
    MonotonicStamp::from_clock_monotonic_ns(domain(), ns)
}

fn identity() -> MeasurementIdentity {
    MeasurementIdentity {
        visual: VisualBinding {
            connection_generation: 1,
            surface_generation: 2,
            geometry_revision: 3,
            size: SurfaceSize {
                physical: PhysicalSize {
                    width: 800,
                    height: 600,
                },
                css_size: [800, 600],
                scale120: 120,
            },
        },
        renderer_generation: 4,
        source: SourceIdentity::Scene {
            session: 6,
            revision: 1,
        },
    }
}

fn baseline() -> NativeCounters {
    NativeCounters {
        attempts: 100,
        successful_submissions: 80,
        source_uploads: 40,
        updates: 300,
    }
}

fn config_at(origin: u64) -> ProbeConfig {
    ProbeConfig::new(
        NONCE,
        ProbeSchedule {
            earliest_start: stamp(origin + 30 * NS),
            deadline: stamp(origin + 300 * NS),
            max_capture_span: Duration::from_secs(130),
            max_fps: 60,
        },
    )
    .unwrap()
}

fn probe() -> Probe {
    Probe::new(config_at(0)).unwrap()
}

fn endpoint(at: u64, counters: NativeCounters) -> CapturedEndpoint {
    CapturedEndpoint::new(
        ReadBracket::new(stamp(at), stamp(at + 1_000_000)).unwrap(),
        identity(),
        counters,
    )
}

fn start(probe: &mut Probe) {
    let ack = probe.capture(Request::new(NONCE, 1, Phase::Start), |_| {
        Ok(endpoint(30 * NS, baseline()))
    });
    assert!(ack.result().is_ok());
    probe.ack_sent(ack);
}

fn finish(probe: &mut Probe, successes: u64) -> Ack {
    let counters = NativeCounters {
        attempts: 110,
        successful_submissions: 80 + successes,
        source_uploads: 42,
        updates: 400,
    };
    probe.capture(Request::new(NONCE, 2, Phase::End), |_| {
        Ok(endpoint(151 * NS, counters))
    })
}

#[test]
fn exact_quantiles_are_post_retirement_submission_gaps_not_source_uploads() {
    let mut probe = probe();
    // Warmup events are not mixed into the measurement distribution.
    probe.record_submission(stamp(10 * NS), identity());
    start(&mut probe);
    for seconds in [31, 32, 34, 38] {
        probe.record_submission(stamp(seconds * NS), identity());
    }
    let ack = finish(&mut probe, 4);
    assert!(ack.result().is_ok());
    probe.ack_sent(ack);
    probe.record_submission(stamp(152 * NS), identity());
    let packet = probe.finish(Some(stamp(153 * NS)));
    assert_eq!(packet.nonce(), NONCE);
    assert_eq!(packet.ack_sends(), [true, true]);
    assert_eq!(packet.submission_timestamps_ns().len(), 4);
    let (start, end) = packet.endpoints();
    let counters = end
        .unwrap()
        .counters()
        .difference(start.unwrap().counters())
        .unwrap();
    assert_eq!(counters.successful_submissions, 4);
    assert_eq!(
        counters.source_uploads, 2,
        "repeated source images still submit"
    );
    assert_eq!(
        packet.gap_quantiles().unwrap(),
        Some(GapQuantiles {
            gap_count: 3,
            p50_ns: 2 * NS,
            p95_ns: 4 * NS,
            p99_ns: 4 * NS,
        })
    );
}

#[test]
fn storage_depends_on_bounded_span_not_machine_uptime() {
    assert_eq!(
        config_at(0).stamp_limit(),
        config_at(8_000_000 * NS).stamp_limit()
    );
    let mut schedule = config_at(0).schedule;
    schedule.max_capture_span = Duration::from_secs(3600);
    assert!(ProbeConfig::new(NONCE, schedule).is_err());
    schedule.max_capture_span = Duration::from_secs(130);
    schedule.max_fps = 241;
    assert!(ProbeConfig::new(NONCE, schedule).is_err());
    schedule.max_fps = 240;
    assert!(ProbeConfig::new(NONCE, schedule).is_ok());
    schedule.max_capture_span = Duration::from_secs(119);
    assert!(ProbeConfig::new(NONCE, schedule).is_err());
}

#[test]
fn one_successful_submission_cannot_invent_frame_quantiles() {
    let mut probe = probe();
    start(&mut probe);
    probe.record_submission(stamp(31 * NS), identity());
    let ack = finish(&mut probe, 1);
    assert!(ack.result().is_ok());
    probe.ack_sent(ack);
    let packet = probe.finish(Some(stamp(160 * NS)));
    assert_eq!(packet.gap_quantiles().unwrap(), None);
}

#[test]
fn missing_identities_and_checked_generation_overflow_do_not_become_complete() {
    let mut missing = probe();
    let ack = missing.capture(Request::new(NONCE, 1, Phase::Start), |_| {
        Ok(CapturedEndpoint::new(
            ReadBracket::new(stamp(30 * NS), stamp(30 * NS + 1)).unwrap(),
            MeasurementIdentity {
                source: SourceIdentity::Web {
                    instance: 1,
                    epoch: 0,
                    viewport_generation: 0,
                    document_revision: 0,
                    property_revision: 0,
                },
                ..identity()
            },
            baseline(),
        ))
    });
    assert_eq!(ack.result(), Err(Fault::IdentityChanged));
    let mut overflowed = probe();
    start(&mut overflowed);
    overflowed.invalidate(Fault::GenerationOverflow);
    assert_eq!(
        overflowed.finish(Some(stamp(160 * NS))).gap_quantiles(),
        Err(QuantileError::Invalid(Fault::GenerationOverflow))
    );
}

#[test]
fn malformed_nonce_sequence_and_phase_never_call_capture() {
    for request in [
        Request::new(NONCE + 1, 1, Phase::Start),
        Request::new(NONCE, 0, Phase::Start),
        Request::new(NONCE, 2, Phase::End),
        Request::new(NONCE, 1, Phase::End),
    ] {
        let mut probe = probe();
        let ack = probe.capture(request, |_| panic!("invalid request invoked capture"));
        assert!(ack.result().is_err());
        assert!(probe.loss().first_fault.is_some());
    }
}

#[test]
fn duplicate_start_is_sticky_and_does_not_replace_original_endpoint() {
    let mut probe = probe();
    start(&mut probe);
    let ack = probe.capture(Request::new(NONCE, 1, Phase::Start), |_| {
        panic!("duplicate start invoked capture")
    });
    assert_eq!(ack.result(), Err(Fault::RequestOrder));
    let packet = probe.finish(None);
    assert_eq!(
        packet.endpoints().0.unwrap().bracket().before().ns(),
        30 * NS
    );
    assert_eq!(packet.loss().first_fault, Some(Fault::RequestOrder));
}

#[test]
fn actual_ack_delivery_is_required_not_capture_intention() {
    let mut probe = probe();
    let ack = probe.capture(Request::new(NONCE, 1, Phase::Start), |_| {
        Ok(endpoint(30 * NS, baseline()))
    });
    assert!(ack.result().is_ok());
    probe.record_submission(stamp(31 * NS), identity());
    assert_eq!(probe.loss().first_fault, Some(Fault::MissingAck));
    let packet = probe.finish(Some(stamp(160 * NS)));
    assert_eq!(packet.ack_sends(), [false, false]);
    assert!(packet.gap_quantiles().is_err());
}

#[test]
fn conservative_span_rejects_slow_first_read_despite_120s_begin_to_begin() {
    let mut probe = probe();
    let ack = probe.capture(Request::new(NONCE, 1, Phase::Start), |_| {
        Ok(CapturedEndpoint::new(
            ReadBracket::new(stamp(30 * NS), stamp(32 * NS)).unwrap(),
            identity(),
            baseline(),
        ))
    });
    probe.ack_sent(ack);
    let ack = probe.capture(Request::new(NONCE, 2, Phase::End), |_| {
        Ok(endpoint(150 * NS, baseline()))
    });
    assert_eq!(ack.result(), Err(Fault::ShortSpan));
}

#[test]
fn stable_source_identity_excludes_frame_pts_but_includes_property_geometry() {
    for changed in [
        MeasurementIdentity {
            source: SourceIdentity::Scene {
                session: 6,
                revision: 2,
            },
            ..identity()
        },
        MeasurementIdentity {
            visual: VisualBinding {
                geometry_revision: 4,
                ..identity().visual
            },
            ..identity()
        },
        MeasurementIdentity {
            source: SourceIdentity::Video {
                session: 6,
                generation: 1,
            },
            ..identity()
        },
    ] {
        let mut probe = probe();
        start(&mut probe);
        probe.record_submission(stamp(31 * NS), changed);
        assert_eq!(probe.loss().first_fault, Some(Fault::IdentityChanged));
    }
}

#[test]
fn clock_domain_reversal_and_duplicate_timestamp_are_invalid() {
    assert!(ReadBracket::new(stamp(2), stamp(1)).is_err());
    let other = MonotonicStamp::from_clock_monotonic_ns(
        ClockDomain {
            namespace_ino: 13,
            ..domain()
        },
        31 * NS,
    );
    assert!(ReadBracket::new(stamp(1), other).is_err());
    for bad in [stamp(31 * NS), stamp(30 * NS), other] {
        let mut probe = probe();
        start(&mut probe);
        probe.record_submission(stamp(31 * NS), identity());
        probe.record_submission(bad, identity());
        assert!(matches!(
            probe.loss().first_fault,
            Some(Fault::ClockDomain | Fault::TimeOrder)
        ));
    }
}

#[test]
fn every_cumulative_stage_reset_and_missing_success_event_is_rejected() {
    for counters in [
        NativeCounters {
            attempts: 99,
            ..baseline()
        },
        NativeCounters {
            successful_submissions: 79,
            ..baseline()
        },
        NativeCounters {
            source_uploads: 39,
            ..baseline()
        },
        NativeCounters {
            updates: 299,
            ..baseline()
        },
    ] {
        let mut probe = probe();
        start(&mut probe);
        let ack = probe.capture(Request::new(NONCE, 2, Phase::End), |_| {
            Ok(endpoint(151 * NS, counters))
        });
        assert_eq!(ack.result(), Err(Fault::CounterReset));
    }
    let mut probe = probe();
    start(&mut probe);
    assert_eq!(finish(&mut probe, 1).result(), Err(Fault::CountMismatch));
}

#[test]
fn cumulative_totals_cannot_mask_more_window_successes_than_attempts() {
    let mut probe = probe();
    start(&mut probe);
    for seconds in [31, 32] {
        probe.record_submission(stamp(seconds * NS), identity());
    }
    let ack = probe.capture(Request::new(NONCE, 2, Phase::End), |_| {
        Ok(endpoint(
            151 * NS,
            NativeCounters {
                successful_submissions: 82,
                ..baseline()
            },
        ))
    });
    assert_eq!(ack.result(), Err(Fault::CounterReset));
    let packet = probe.finish(Some(stamp(160 * NS)));
    assert_eq!(packet.loss().first_fault, Some(Fault::CounterReset));
    assert_eq!(packet.submission_timestamps_ns().len(), 2);
    assert_eq!(
        packet.gap_quantiles(),
        Err(QuantileError::Invalid(Fault::CounterReset))
    );
}

#[test]
fn timestamp_overflow_preserves_all_retained_events_and_marks_unknown() {
    let mut probe = probe();
    start(&mut probe);
    let limit = probe.config.stamp_limit;
    for index in 0..=limit {
        probe.record_submission(stamp(31 * NS + index as u64), identity());
    }
    assert_eq!(probe.loss().first_fault, Some(Fault::TimestampOverflow));
    let packet = probe.finish(Some(stamp(160 * NS)));
    assert_eq!(packet.submission_timestamps_ns().len(), limit);
    assert!(packet.gap_quantiles().is_err());
}

#[test]
fn missing_end_deadline_capture_failure_and_unconfirmed_retirement_never_analyze() {
    let mut missing = probe();
    start(&mut missing);
    assert!(
        missing
            .finish(Some(stamp(160 * NS)))
            .gap_quantiles()
            .is_err()
    );
    let mut expired = probe();
    expired.tick(stamp(300 * NS));
    assert_eq!(expired.loss().first_fault, Some(Fault::Deadline));
    let mut failed = probe();
    assert_eq!(
        failed
            .capture(Request::new(NONCE, 1, Phase::Start), |_| Err(
                Fault::CaptureFailed
            ))
            .result(),
        Err(Fault::CaptureFailed)
    );
    let mut retired = probe();
    start(&mut retired);
    let ack = finish(&mut retired, 0);
    retired.ack_sent(ack);
    assert_eq!(
        retired.finish(None).gap_quantiles(),
        Err(QuantileError::Invalid(Fault::RetirementUnconfirmed))
    );
}

#[test]
fn full_binary_protocol_rejects_oversized_reserved_and_unknown_phase() {
    let request = Request::new(NONCE, 1, Phase::Start);
    assert_eq!(Request::decode(&request.encode()).unwrap(), request);
    let mut bytes = request.encode().to_vec();
    bytes.push(0);
    assert_eq!(Request::decode(&bytes), Err(Fault::MalformedRequest));
    let mut bytes = request.encode();
    bytes[31] = 1;
    assert_eq!(Request::decode(&bytes), Err(Fault::MalformedRequest));
    bytes = request.encode();
    bytes[24] = 99;
    assert_eq!(Request::decode(&bytes), Err(Fault::MalformedRequest));
    assert_eq!(Request::decode(&[0; 3]), Err(Fault::MalformedRequest));
}

// Decode the actual received datagram independently of the redundant poll status.
// ACK wire times carry no ClockDomain; that remains in the retained Probe capture.
fn received_ack(client: &UnixDatagram) -> (Request, Result<[u64; 2], u8>) {
    let mut bytes = [0; ACK_BYTES + 1];
    assert_eq!(client.recv(&mut bytes).unwrap(), ACK_BYTES);
    assert_eq!(&bytes[..8], b"WLACK001");
    assert_eq!(&bytes[26..32], &[0; 6], "reserved ACK bytes");
    let word = |range: std::ops::Range<usize>| u64::from_le_bytes(bytes[range].try_into().unwrap());
    let phase = match bytes[24] {
        1 => Phase::Start,
        2 => Phase::End,
        other => panic!("unexpected ACK phase {other}"),
    };
    let request = Request::new(word(8..16), word(16..24), phase);
    let times = [word(32..40), word(40..48)];
    let result = if bytes[25] == 0 {
        Ok(times)
    } else {
        assert_eq!(times, [0, 0], "rejected ACK cannot contain capture times");
        Err(bytes[25])
    };
    (request, result)
}

#[test]
fn nonblocking_transport_captures_and_delivers_actual_ack_once() {
    let (server, client) = UnixDatagram::pair().unwrap();
    client.set_nonblocking(true).unwrap();
    let mut control = Control::new(server).unwrap();
    let mut probe = probe();
    assert_eq!(
        control.poll(&mut probe, stamp(29 * NS), |_| panic!("idle capture")),
        ControlPoll::Idle
    );
    client
        .send(&Request::new(NONCE, 1, Phase::Start).encode())
        .unwrap();
    let result = control.poll(&mut probe, stamp(30 * NS), |_| {
        Ok(endpoint(30 * NS, baseline()))
    });
    assert_eq!(result, ControlPoll::AckSent);
    let (request, result) = received_ack(&client);
    assert_eq!(request, Request::new(NONCE, 1, Phase::Start));
    assert_eq!(result, Ok([30 * NS, 30 * NS + 1_000_000]));
    let captured = probe
        .start
        .as_ref()
        .expect("actual accepted capture retained");
    assert_eq!(captured.bracket(), endpoint(30 * NS, baseline()).bracket());
    assert_eq!(captured.identity(), identity());
    assert_eq!(captured.counters(), baseline());
    assert_eq!(probe.loss().first_fault, None);
    assert_eq!(probe.acks_sent, [true, false]);
    assert_eq!(
        control.poll(&mut probe, stamp(31 * NS), |_| panic!("idle capture")),
        ControlPoll::Idle
    );
}

#[test]
fn full_ack_sink_loses_evidence_without_blocking_or_claiming_delivery() {
    let (server, client) = UnixDatagram::pair().unwrap();
    let mut control = Control::new(server).unwrap();
    let mut full = false;
    for _ in 0..4096 {
        match control.socket.send(&[0; ACK_BYTES]) {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                full = true;
                break;
            }
            Ok(ACK_BYTES) => {}
            other => panic!("unexpected queue fill: {other:?}"),
        }
    }
    assert!(full, "bounded queue-fill control did not reach full sink");
    client
        .send(&Request::new(NONCE, 1, Phase::Start).encode())
        .unwrap();
    let mut probe = probe();
    assert_eq!(
        control.poll(&mut probe, stamp(30 * NS), |_| Ok(endpoint(
            30 * NS,
            baseline()
        ))),
        ControlPoll::EvidenceInvalid
    );
    assert_eq!(probe.loss().first_fault, Some(Fault::AckLost));
    assert_eq!(probe.acks_sent, [false, false]);
}

#[test]
fn malformed_flood_consumes_only_one_datagram_per_control_boundary() {
    let (server, client) = UnixDatagram::pair().unwrap();
    client.set_nonblocking(true).unwrap();
    let mut control = Control::new(server).unwrap();
    client.send(&[0; REQUEST_BYTES + 10]).unwrap();
    client
        .send(&Request::new(NONCE, 1, Phase::Start).encode())
        .unwrap();
    let mut probe = probe();
    assert_eq!(
        control.poll(&mut probe, stamp(30 * NS), |_| panic!("malformed capture")),
        ControlPoll::AckSent
    );
    assert_eq!(probe.loss().first_fault, Some(Fault::MalformedRequest));
    let (request, result) = received_ack(&client);
    assert_eq!(request, Request::new(NONCE, 0, Phase::Start));
    assert_eq!(result, Err(Fault::MalformedRequest as u8));
    assert!(probe.start.is_none());
    assert!(probe.end.is_none());
    assert_eq!(probe.acks_sent, [false, false]);
    assert_eq!(
        control.poll(&mut probe, stamp(31 * NS), |_| panic!(
            "invalid evidence capture"
        )),
        ControlPoll::AckSent
    );
    // The second queued request is decoded, then explicitly rejected because the
    // previous malformed datagram invalidated the probe; no capture is fabricated.
    let (request, result) = received_ack(&client);
    assert_eq!(request, Request::new(NONCE, 1, Phase::Start));
    assert_eq!(result, Err(Fault::MalformedRequest as u8));
    assert_eq!(probe.loss().first_fault, Some(Fault::MalformedRequest));
    assert!(probe.start.is_none());
    assert!(probe.end.is_none());
    assert_eq!(probe.acks_sent, [false, false]);
}
