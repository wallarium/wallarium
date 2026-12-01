use super::*;

const BOOT: &str = "12345678-1234-5678-9abc-0123456789ab\n";

fn clock() -> Clock {
    Clock(parse_domain(BOOT, "monotonic -1 500000000\nboottime 2 0\n", 3, 4).unwrap())
}

#[cfg(target_os = "linux")]
fn config(clock: Clock) -> Value {
    json!({"schema":1,"nonce":9,"local":"wlr-measure-unit-local-name","peer":"wlr-measure-unit-peer-name",
        "clock_domain":domain_json(clock.0),"earliest_start_ns":1_000_000_000_u64,
        "deadline_ns":151_000_000_000_u64,"max_capture_span_ns":125_000_000_000_u64,"max_fps":60,
        "source_binding":"a".repeat(64)})
}

#[test]
fn kernel_clock_domain_preserves_negative_seconds_and_refuses_partial_or_ambiguous_identity() {
    let domain = clock().0;
    assert_eq!(domain.monotonic_offset_ns, -500_000_000);
    assert_eq!(domain.boottime_offset_ns, 2_000_000_000);
    assert_eq!(
        domain.boot_id,
        [
            0x12, 0x34, 0x56, 0x78, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0x01, 0x23, 0x45, 0x67,
            0x89, 0xab
        ]
    );
    for offsets in [
        "",
        "monotonic 0 0",
        "monotonic 0 0\nboottime 0 1000000000",
        "monotonic 0 0\nmonotonic 0 0\nboottime 0 0",
        "monotonic 0 0\nboottime 0 0\nextra 0 0",
    ] {
        assert!(parse_domain(BOOT, offsets, 3, 4).is_err(), "{offsets}");
    }
    for boot in [
        "",
        "00000000-0000-0000-0000-000000000000",
        "12345678_1234-5678-9abc-0123456789ab",
        "12345678-1234-5678-9abc-0123456789aB",
    ] {
        assert!(parse_domain(boot, "monotonic 0 0\nboottime 0 0", 3, 4).is_err());
    }
    assert!(parse_domain(BOOT, "monotonic 0 0\nboottime 0 0", 3, 0).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn explicit_measurement_config_refuses_duplicate_fields_wrong_domain_caps_and_hostile_names_before_socket_setup()
 {
    let clock = clock();
    let mut baseline = config(clock);
    baseline["local"] = json!(format!("wlr-measure-refusals-{}-app", std::process::id()));
    baseline["peer"] = json!(format!("wlr-measure-refusals-{}-env", std::process::id()));
    // A valid prebound peer means a missed early validation cannot pass this
    // control merely because the final connect would otherwise fail.
    let _peer = UnixDatagram::bind_addr(&address(&baseline["peer"]).unwrap()).unwrap();
    let raw = serde_json::to_string(&baseline).unwrap();
    let duplicated = raw.replacen('{', "{\"schema\":1,", 1);
    assert!(
        configure(&duplicated, 60, clock)
            .err()
            .unwrap()
            .to_string()
            .contains("canonical compact JSON")
    );
    assert!(configure(&serde_json::to_string_pretty(&baseline).unwrap(), 60, clock).is_err());
    assert!(configure(&" ".repeat(CONFIG_LIMIT + 1), 60, clock).is_err());
    for (key, value) in [
        ("schema", json!(true)),
        ("nonce", json!(0)),
        ("max_fps", json!(59)),
        ("deadline_ns", json!(1)),
        ("max_capture_span_ns", json!(u64::MAX)),
        ("clock_domain", json!({})),
        ("source_binding", json!("A".repeat(64))),
        ("local", json!("/tmp/socket")),
        ("peer", baseline["local"].clone()),
        ("local", json!("wlr-measure-name\u{0000}bad")),
    ] {
        let mut bad = baseline.clone();
        bad[key] = value;
        assert!(
            configure(&serde_json::to_string(&bad).unwrap(), 60, clock).is_err(),
            "{key}"
        );
    }
}

#[test]
fn offsets_require_current_and_children_namespaces_to_be_equal_and_stable() {
    let same = (3, 4);
    validate_namespaces(same, same, same, same).unwrap();
    for observed in [
        ((3, 5), same, same, same),
        (same, (3, 5), same, same),
        (same, same, (3, 5), same),
        (same, same, same, (3, 5)),
        ((4, 4), same, same, same),
    ] {
        let error =
            validate_namespaces(observed.0, observed.1, observed.2, observed.3).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("current/children time namespaces differ or changed")
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn abstract_control_uses_explicit_connected_owned_pair_without_files_or_inherited_descriptors() {
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut value = config(clock());
    value["local"] = json!(format!(
        "wlr-measure-test-{}-{serial}-app",
        std::process::id()
    ));
    value["peer"] = json!(format!(
        "wlr-measure-test-{}-{serial}-env",
        std::process::id()
    ));
    let peer = UnixDatagram::bind_addr(&address(&value["peer"]).unwrap()).unwrap();
    let active = configure(&serde_json::to_string(&value).unwrap(), 60, clock()).unwrap();
    peer.connect_addr(&address(&value["local"]).unwrap())
        .unwrap();
    assert_eq!(active.binding, "a".repeat(64));
    // Occupied local name is refused; the existing owner's socket is retained.
    assert!(configure(&serde_json::to_string(&value).unwrap(), 60, clock()).is_err());
    drop(active);
    // The abstract name is released when the last descriptor closes. A child that
    // a sibling test is spawning can hold a duplicate until its execve closes the
    // CLOEXEC copy, so the release is awaited (bounded) rather than assumed.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let local = address(&value["local"]).unwrap();
    while UnixDatagram::bind_addr(&local).is_err() {
        assert!(
            std::time::Instant::now() < deadline,
            "dropped control socket kept its abstract name"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
fn combined_export_bound_keeps_web_packet_and_makes_lost_measurement_explicitly_unknown() {
    let bytes = completion_bytes_at_limit(
        json!({"event":"web-completion","packets":[{"retired":true}],
        "native_measurement":{"submission_timestamps_ns":"x".repeat(1000)}}),
        300,
    )
    .unwrap();
    assert!(bytes.len() <= 301 && bytes.ends_with(b"\n"));
    let result: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result["packets"][0]["retired"], true);
    assert_eq!(result["native_measurement"]["status"], "UNKNOWN");
    assert!(
        result["native_measurement"]
            .get("submission_timestamps_ns")
            .is_none()
    );
    assert!(completion_bytes_at_limit(json!({"packets":["x".repeat(1000)]}), 300).is_err());
}

#[test]
fn actual_production_measurement_boundary_is_four_mib_json_plus_one_newline_and_legacy_web_is_preserved()
 {
    let empty = json!({"event":"native-measurement","payload":""});
    let overhead = serde_json::to_vec(&empty).unwrap().len();
    let exact = json!({"event":"native-measurement","payload":"x".repeat((4 << 20)-overhead)});
    let bytes = completion_bytes(exact).unwrap();
    assert_eq!(bytes.len(), (4 << 20) + 1);
    assert_eq!(bytes.last(), Some(&b'\n'));
    let overflow = json!({"event":"native-measurement","payload":"x".repeat((4 << 20)-overhead+1)});
    let bytes = completion_bytes(overflow).unwrap();
    let loss: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(bytes.len() < 1024);
    assert_eq!(loss["status"], "UNKNOWN");
    assert_eq!(loss["export_fault"], "CombinedEnvelopeOverflow");
    assert!(loss.get("payload").is_none());

    let web = json!({"event":"web-completion","packets":[{"payload":"w".repeat((4 << 20)+1024)}],"native_measurement":null});
    let legacy = completion_bytes(web.clone()).unwrap();
    assert!(legacy.len() > (4 << 20) + 1 && legacy.len() <= (8 << 20) + 65537);
    assert_eq!(serde_json::from_slice::<Value>(&legacy).unwrap(), web);
    let mut combined = web;
    combined["native_measurement"] = json!({"nonce":9,"status":"UNVERIFIED"});
    let bytes = completion_bytes(combined).unwrap();
    let loss: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(bytes.len() <= (4 << 20) + 1);
    assert_eq!(loss["web_lifecycle_evidence"], "NOT_EXPORTED");
    assert_eq!(loss["measurement_evidence"], "NOT_EXPORTED");
    assert!(
        loss.get("packets").is_none(),
        "no truncated or substitute lifecycle packet"
    );
}
