use super::*;

const LOGIN1: &str = "org.freedesktop.login1";
const SESSION: &str = "/org/freedesktop/login1/session/_37";
const SESSION_INTERFACE: &str = "org.freedesktop.login1.Session";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

#[test]
fn dbus_codec_reads_both_byte_orders_and_refuses_oversize() {
    // Our own call parses back.
    let (signature, body) = strings(&[SESSION_INTERFACE, "LockedHint"]);
    let call = message(
        &Header {
            kind: METHOD_CALL,
            serial: 7,
            path: SESSION,
            interface: PROPERTIES,
            member: "Get",
            destination: Some(LOGIN1),
            reply_serial: None,
        },
        &signature,
        &body,
    );
    assert_eq!(frame_len(&call[..16]).unwrap(), call.len());
    let parsed = parse(&call).unwrap();
    assert_eq!(parsed.kind, METHOD_CALL);
    assert_eq!(parsed.serial, 7);
    assert_eq!(parsed.path.as_deref(), Some(SESSION));
    assert_eq!(parsed.member.as_deref(), Some("Get"));
    assert_eq!(parsed.signature, "ss");
    assert_eq!(parsed.body, body);

    // A big-endian reply to Get: `v` holding `b` true, reply to serial 3.
    let mut frame = vec![b'B', METHOD_RETURN, 0, 1];
    frame.extend_from_slice(&8u32.to_be_bytes()); // body length
    frame.extend_from_slice(&5u32.to_be_bytes()); // serial
    frame.extend_from_slice(&15u32.to_be_bytes()); // field array length
    frame.extend_from_slice(&[5, 1, b'u', 0]);
    frame.extend_from_slice(&3u32.to_be_bytes());
    frame.extend_from_slice(&[8, 1, b'g', 0, 1, b'v', 0, 0]);
    frame.extend_from_slice(&[1, b'b', 0, 0]);
    frame.extend_from_slice(&1u32.to_be_bytes());
    assert_eq!(frame_len(&frame[..16]).unwrap(), frame.len());
    let parsed = parse(&frame).unwrap();
    assert_eq!(parsed.reply_serial, Some(3));
    assert!(parsed.variant_bool().unwrap());

    // An unknown byte order, a non-boolean variant and an oversize message.
    let mut bad = frame.clone();
    bad[0] = b'x';
    assert!(frame_len(&bad[..16]).is_err());
    let mut wrong = frame.clone();
    wrong[33] = b's';
    assert!(parse(&wrong).unwrap().variant_bool().is_err());
    let mut huge = frame;
    huge[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
    assert!(frame_len(&huge[..16]).is_err());
}

#[test]
fn dbus_bus_address_and_identity() {
    assert_eq!(
        bus_path("unix:path=/run/dbus/system_bus_socket"),
        Some(PathBuf::from("/run/dbus/system_bus_socket"))
    );
    assert_eq!(
        bus_path("unix:abstract=/tmp/x;unix:guid=1,path=/bus"),
        Some(PathBuf::from("/bus"))
    );
    assert_eq!(bus_path("tcp:host=localhost,port=1"), None);
    assert_eq!(external_identity(1000), "31303030");
}
