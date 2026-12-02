//! Actual bounded AssetServer + Common resolver + production projection controls.
use super::*;
use crate::{cef_preset_fixture::Fixture, cef_properties::UserProperties};
use serde_json::{Value, json};

fn event(properties: &UserProperties) -> Value {
    serde_json::from_slice(properties.bytes()).unwrap()
}
fn get(server: &mut AssetServer, target: &str) -> Vec<u8> {
    let mut client = TcpStream::connect_timeout(
        &server.listener.local_addr().unwrap(),
        Duration::from_secs(1),
    )
    .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    client
        .write_all(
            format!(
                "GET {target} HTTP/1.1\r\nHost: {}\r\n\r\n",
                server.listener.local_addr().unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
    client.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut response = Vec::new();
    loop {
        assert!(Instant::now() < deadline, "own bounded import HTTP request");
        server.tick().unwrap();
        let mut chunk = [0; 8192];
        match client.read(&mut chunk) {
            Ok(0) => return response,
            Ok(count) => {
                assert!(response.len() + count <= 4 * 1024 * 1024 + 8192);
                response.extend_from_slice(&chunk[..count]);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(error) => panic!("own HTTP socket: {error}"),
        }
    }
}
fn body(response: &[u8]) -> &[u8] {
    let start = response
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap()
        + 4;
    &response[start..]
}
fn configured(fixture: &Fixture) -> UserProperties {
    UserProperties::from_resolved(&fixture.resolve(
        json!({"second":"files/same.png"}),
        json!({"picture":"files/same.png","flag":true,"external":"not a user property"}),
    ))
    .unwrap()
}
#[test]
fn selected_origin_url_production_http_and_png_pixels_are_exact() {
    let fixture = Fixture::new();
    let resolved = fixture.resolve(
        json!({"second":"files/same.png"}),
        json!({"picture":"files/same.png","flag":true,"external":"not a user property"}),
    );
    let properties = UserProperties::from_resolved(&resolved).unwrap();
    let projected = event(&properties);
    assert_eq!(
        resolved.properties().definitions()["picture"].value(),
        Some(&json!("files/same.png"))
    );
    assert_eq!(
        resolved.properties().definitions()["picture"].authored()["value"],
        ""
    );
    assert!(projected.get("external").is_none());
    assert_eq!(projected["nil"]["value"], Value::Null);
    assert_eq!(projected["empty"]["value"], "");
    assert!(projected["absent"].get("value").is_none());
    let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    server
        .install_imports(properties.imports().unwrap().mounted().unwrap())
        .unwrap();
    for (key, color) in [
        ("picture", [17, 101, 231, 255]),
        ("second", [13, 53, 193, 255]),
    ] {
        let url = projected[key]["value"].as_str().unwrap();
        assert!(url.starts_with("/__wlr_imports_v1/"));
        assert!(!url.contains("files/") && !url.contains("file:"));
        let response = get(&mut server, url);
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(
            response
                .windows(25)
                .any(|bytes| bytes == b"Content-Type: image/png\r\n")
        );
        assert_eq!(body(&response), Fixture::png(color));
        let image = image::load_from_memory_with_format(body(&response), image::ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(image.dimensions(), (2, 2));
        assert_eq!(image.as_raw().len(), 16);
        assert!(image.pixels().all(|pixel| pixel.0 == color));
    }
    assert_ne!(projected["picture"]["value"], projected["second"]["value"]);
    assert_eq!(
        body(&get(&mut server, "/same.png")),
        Fixture::png([90, 80, 70, 255])
    );
}
#[test]
fn deterministic_base_collision_and_unknown_namespaces_never_shadow_or_fall_back() {
    let fixture = Fixture::new();
    let properties = configured(&fixture);
    let projected = event(&properties);
    let route = projected["picture"]["value"].as_str().unwrap();
    let authored = "/__wlr_imports_v1/ordinary.png";
    std::fs::create_dir(fixture.base.join("__wlr_imports_v1")).unwrap();
    std::fs::write(
        fixture.base.join(&authored[1..]),
        Fixture::png([30, 40, 50, 255]),
    )
    .unwrap();
    let mut plain = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    assert_eq!(
        body(&get(&mut plain, authored)),
        Fixture::png([30, 40, 50, 255]),
        "no-import projects retain their ordinary namespace"
    );
    assert!(
        plain
            .install_imports(properties.imports().unwrap().mounted().unwrap())
            .is_err(),
        "even a nonmapped authored file forbids import namespace shadowing"
    );
    std::fs::remove_dir_all(fixture.base.join("__wlr_imports_v1")).unwrap();
    let collision = fixture.base.join(&route[1..]);
    std::fs::create_dir_all(collision.parent().unwrap()).unwrap();
    std::fs::write(&collision, Fixture::png([255, 0, 0, 255])).unwrap();
    let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    assert!(matches!(
        server.install_imports(properties.imports().unwrap().mounted().unwrap()),
        Err(WebError::Asset(_))
    ));
    std::fs::remove_dir_all(fixture.base.join("__wlr_imports_v1")).unwrap();
    server
        .install_imports(properties.imports().unwrap().mounted().unwrap())
        .unwrap();
    let forged = "/__wlr_imports_v1/ffffffffffffffffffffffffffffffff/99.png";
    let forged_file = fixture.base.join(&forged[1..]);
    std::fs::create_dir_all(forged_file.parent().unwrap()).unwrap();
    std::fs::write(forged_file, b"must not fall back").unwrap();
    for target in [
        forged.to_owned(),
        route.replace("/0.png", "/00.png"),
        route.replace("__wlr_imports", "__wlr%5Fimports"),
        format!("{route}/../index.html"),
        route.replace("/0.png", "/%2e%2e%2findex.html"),
        route.replace("/0.png", "/%252e%252e.png"),
    ] {
        assert!(
            get(&mut server, &target).starts_with(b"HTTP/1.1 404 Not Found\r\n"),
            "{target}"
        );
    }
    assert!(get(&mut server, route).starts_with(b"HTTP/1.1 200 OK\r\n"));
}
#[test]
fn imports_charge_the_existing_shared_request_and_byte_budgets() {
    let fixture = Fixture::new();
    let properties = configured(&fixture);
    let projected = event(&properties);
    let route = projected["picture"]["value"].as_str().unwrap();
    let url = format!("https://wallpaper.invalid{route}");
    let mut assets = WebAssets::open(&fixture.base, "index.html").unwrap();
    assets
        .install_imports(properties.imports().unwrap().mounted().unwrap())
        .unwrap();
    for _ in 0..512 {
        assert!(
            crate::assets::tests::buffered_get(&mut assets, &url)
                .unwrap()
                .is_some()
        );
    }
    assert!(matches!(
        crate::assets::tests::buffered_get(&mut assets, &url),
        Err(WebError::Limit(_))
    ));
    let large = std::fs::OpenOptions::new()
        .write(true)
        .open(fixture.outer.join("files/same.png"))
        .unwrap();
    large.set_len(4 * 1024 * 1024).unwrap();
    let large_properties = configured(&fixture);
    let projected = event(&large_properties);
    let url = format!(
        "https://wallpaper.invalid{}",
        projected["picture"]["value"].as_str().unwrap()
    );
    let mut assets = WebAssets::open(&fixture.base, "index.html").unwrap();
    assets
        .install_imports(large_properties.imports().unwrap().mounted().unwrap())
        .unwrap();
    for _ in 0..7 {
        assert!(
            crate::assets::tests::buffered_get(&mut assets, &url)
                .unwrap()
                .is_some()
        );
    }
    assert!(matches!(
        crate::assets::tests::buffered_get(&mut assets, &url),
        Err(WebError::Limit(_))
    ));
}
#[test]
fn import_source_type_path_origin_and_size_fail_closed() {
    let fixture = Fixture::new();
    for value in [
        json!(true),
        json!(42),
        json!("files/missing.png"),
        json!("files/../same.png"),
        json!("../same.png"),
        json!("files/not.png/../../same.png"),
        json!("files/%2e%2e.png"),
        json!("files/same.jpg"),
    ] {
        assert!(
            UserProperties::from_resolved(&fixture.resolve(json!({}), json!({"picture":value})))
                .is_err()
        );
    }
    std::os::unix::fs::symlink(
        fixture.inner.join("files/same.png"),
        fixture.outer.join("files/link.png"),
    )
    .unwrap();
    assert!(
        UserProperties::from_resolved(
            &fixture.resolve(json!({}), json!({"picture":"files/link.png"}))
        )
        .is_err()
    );
    let large = std::fs::File::create(fixture.outer.join("files/large.png")).unwrap();
    large.set_len(4 * 1024 * 1024 + 1).unwrap();
    assert!(
        UserProperties::from_resolved(
            &fixture.resolve(json!({}), json!({"picture":"files/large.png"}))
        )
        .is_err()
    );
    let first = fixture.resolve(json!({}), json!({"picture":"files/same.png"}));
    let second = fixture.resolve(json!({}), json!({"picture":"files/same.png"}));
    assert!(
        second
            .open_import(
                first.value_import_origin("picture").unwrap(),
                "files/same.png"
            )
            .is_err()
    );
    assert!(UserProperties::from_snapshot(first.properties()).is_err());
    std::fs::write(
        fixture.outer.join("files/цвет 100%2e.png"),
        Fixture::png([77, 88, 99, 255]),
    )
    .unwrap();
    let literal_name = fixture.resolve(json!({}), json!({"picture":"files/цвет 100%2e.png"}));
    let named = UserProperties::from_resolved(&literal_name).unwrap();
    let named_event = event(&named);
    let url = named_event["picture"]["value"].as_str().unwrap();
    let (bytes, mime) = named
        .imports()
        .unwrap()
        .mounted()
        .unwrap()
        .read_with_mime(&url[1..])
        .unwrap()
        .unwrap();
    assert_eq!(
        bytes,
        Fixture::png([77, 88, 99, 255]),
        "filesystem percent/Unicode is literal; route has no decoded filename"
    );
    assert_eq!(mime, "image/png");

    for value in [json!(null), json!("")] {
        let properties = UserProperties::from_resolved(
            &fixture.resolve(json!({}), json!({"picture":value.clone()})),
        )
        .unwrap();
        assert_eq!(event(&properties)["picture"]["value"], value);
    }
    assert!(
        UserProperties::from_resolved(
            &fixture.resolve(json!({}), json!({"directory":"files/same.png"}))
        )
        .is_err()
    );
    fixture.schema(json!({"x":{"type":"directory","mode":"fetchall","value":""}}));
    assert!(UserProperties::from_resolved(&fixture.resolve(json!({}), json!({}))).is_err());
}

#[test]
fn jpeg_winning_origin_http_magic_mime_bytes_and_fixed_pixels() {
    let fixture = Fixture::new();
    let bytes = Fixture::jpeg();
    std::fs::write(
        fixture.base.join("same.jpg"),
        Fixture::png([255, 0, 0, 255]),
    )
    .unwrap();
    std::fs::write(
        fixture.inner.join("files/same.jpeg"),
        Fixture::png([0, 255, 0, 255]),
    )
    .unwrap();
    std::fs::write(fixture.outer.join("files/same.jpeg"), &bytes).unwrap();
    for suffix in ["jpeg", "jpg"] {
        let path = format!("files/same.{suffix}");
        std::fs::write(fixture.outer.join(&path), &bytes).unwrap();
        let resolved = fixture.resolve(json!({}), json!({"picture":path,"flag":true}));
        let properties = UserProperties::from_resolved(&resolved).unwrap();
        let projected = event(&properties);
        let url = projected["picture"]["value"].as_str().unwrap();
        let anchored = fixture.outer.join(format!("files/retained-{suffix}"));
        std::fs::rename(fixture.outer.join(&path), &anchored).unwrap();
        std::fs::write(fixture.outer.join(&path), Fixture::png([255, 0, 0, 255])).unwrap();
        let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
        server
            .install_imports(properties.imports().unwrap().mounted().unwrap())
            .unwrap();
        let response = get(&mut server, url);
        assert!(
            response
                .windows(26)
                .any(|part| part == b"Content-Type: image/jpeg\r\n")
        );
        assert_eq!(body(&response), bytes);
        let pixels = image::load_from_memory_with_format(body(&response), image::ImageFormat::Jpeg)
            .unwrap()
            .to_rgb8();
        assert_eq!(pixels.dimensions(), (64, 32));
        for (x, y, pixel) in pixels.enumerate_pixels() {
            let expected = [32u8, 96, 160, 224][usize::from(y >= 16) * 2 + usize::from(x >= 32)];
            assert!(
                pixel
                    .0
                    .iter()
                    .all(|channel| channel.abs_diff(expected) <= 1),
                "fixed JPEG DC oracle ({x},{y}) {pixel:?}"
            );
        }
        let collision = fixture.base.join(url.trim_start_matches('/'));
        std::fs::create_dir_all(collision.parent().unwrap()).unwrap();
        std::fs::write(collision, Fixture::png([255, 0, 0, 255])).unwrap();
        assert_eq!(
            body(&get(&mut server, url)),
            bytes,
            "base collision cannot replace anchored selected JPEG"
        );
        std::fs::remove_dir_all(fixture.base.join("__wlr_imports_v1")).unwrap();
    }
}
#[test]
fn jpeg_malformed_magic_truncation_dimension_working_budget_and_mutation_refuse() {
    let fixture = Fixture::new();
    let path = fixture.outer.join("files/image.jpg");
    let resolve = || fixture.resolve(json!({}), json!({"picture":"files/image.jpg"}));
    let valid = Fixture::jpeg();
    let mut huge = valid.clone();
    let sof = huge
        .windows(2)
        .position(|part| part == [0xff, 0xc0])
        .unwrap();
    huge[sof + 5..sof + 9].copy_from_slice(&[0x40, 0x00, 0x40, 0x00]);
    let mut over_side = huge.clone();
    over_side[sof + 7..sof + 9].copy_from_slice(&[0x40, 0x01]);
    for bytes in [
        b"GIF89a not admitted".to_vec(),
        valid[..valid.len() - 1].to_vec(),
        valid[..20].to_vec(),
        vec![0xff, 0xd8, 0xff, 0xda, 0, 1, 0xff, 0xd9],
        huge,
        over_side,
    ] {
        std::fs::write(&path, bytes).unwrap();
        assert!(UserProperties::from_resolved(&resolve()).is_err());
    }
    std::fs::write(&path, &valid).unwrap();
    let properties = UserProperties::from_resolved(&resolve()).unwrap();
    let projected = event(&properties);
    let url = format!(
        "https://wallpaper.invalid{}",
        projected["picture"]["value"].as_str().unwrap()
    );
    let mut assets = WebAssets::open(&fixture.base, "index.html").unwrap();
    assets
        .install_imports(properties.imports().unwrap().mounted().unwrap())
        .unwrap();
    let mut changed = valid.clone();
    let middle = changed.len() / 2;
    changed[middle] ^= 1;
    std::fs::write(&path, &changed).unwrap();
    assert!(
        crate::assets::tests::buffered_get(&mut assets, &url).is_err(),
        "same-size magic-preserving content mutation is refused without codec work"
    );
    std::fs::write(&path, b"not a JPEG anymore").unwrap();
    assert!(crate::assets::tests::buffered_get(&mut assets, &url).is_err());
    std::fs::write(&path, &valid).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(4 * 1024 * 1024 + 1).unwrap();
    assert!(UserProperties::from_resolved(&resolve()).is_err());
}

#[test]
fn static_webp_winning_origin_http_bytes_mime_and_literal_rgba() {
    let fixture = Fixture::new();
    let bytes = Fixture::webp();
    std::fs::write(
        fixture.base.join("same.webp"),
        Fixture::png([255, 0, 0, 255]),
    )
    .unwrap();
    std::fs::write(
        fixture.inner.join("files/same.webp"),
        Fixture::png([0, 255, 0, 255]),
    )
    .unwrap();
    let selected = fixture.outer.join("files/same.webp");
    std::fs::write(&selected, &bytes).unwrap();
    let resolved = fixture.resolve(
        json!({"picture":"files/same.webp"}),
        json!({"picture":"files/same.webp","flag":true}),
    );
    let properties = UserProperties::from_resolved(&resolved).unwrap();
    let projected = event(&properties);
    let url = projected["picture"]["value"].as_str().unwrap();
    assert!(url.starts_with("/__wlr_imports_v1/"));
    assert!(url.ends_with(".png"), "opaque slot label stays compatible");
    std::fs::rename(&selected, fixture.outer.join("files/retained-webp")).unwrap();
    std::fs::write(&selected, Fixture::png([255, 0, 255, 255])).unwrap();
    let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    server
        .install_imports(properties.imports().unwrap().mounted().unwrap())
        .unwrap();
    let response = get(&mut server, url);
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(
        response
            .windows(26)
            .any(|part| part == b"Content-Type: image/webp\r\n")
    );
    assert_eq!(body(&response), bytes);
    let decoded = image::load_from_memory_with_format(body(&response), image::ImageFormat::WebP)
        .unwrap()
        .to_rgba8();
    assert_eq!(decoded.dimensions(), (2, 2));
    assert_eq!(
        decoded.as_raw(),
        &[
            17, 53, 193, 255, 231, 101, 17, 128, 33, 99, 165, 255, 201, 37, 83, 64
        ]
    );
    let collision = fixture.base.join(url.trim_start_matches('/'));
    std::fs::create_dir_all(collision.parent().unwrap()).unwrap();
    std::fs::write(collision, Fixture::png([255, 0, 0, 255])).unwrap();
    assert_eq!(
        body(&get(&mut server, url)),
        bytes,
        "base collision cannot replace anchored WebP"
    );
}

#[test]
fn static_webp_bad_container_animation_budget_and_content_mutation_refuse() {
    fn riff(chunks: &[u8]) -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&((chunks.len() + 4) as u32).to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(chunks);
        bytes
    }
    fn chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = kind.to_vec();
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(payload);
        if !payload.len().is_multiple_of(2) {
            bytes.push(0);
        }
        bytes
    }
    let fixture = Fixture::new();
    let valid = Fixture::webp();
    let path = fixture.outer.join("files/selected.webp");
    let resolve = || fixture.resolve(json!({}), json!({"picture":"files/selected.webp"}));
    let mut bad_length = valid.clone();
    bad_length[4..8].copy_from_slice(&0u32.to_le_bytes());
    let mut wrong_riff = valid.clone();
    wrong_riff[8..12].copy_from_slice(b"WAVE");
    // Animation metadata plus a real lossless image frame; Common must reject
    // animation explicitly, not flatten the first frame or decode it as still.
    let mut extended = [0; 10];
    extended[0] = 2;
    extended[4] = 1;
    extended[7] = 1;
    let mut frame = vec![0; 16];
    frame[6] = 1;
    frame[9] = 1;
    frame[12] = 100;
    frame.extend_from_slice(&valid[12..]);
    let mut animation = chunk(b"VP8X", &extended);
    animation.extend(chunk(b"ANIM", &[0; 6]));
    animation.extend(chunk(b"ANMF", &frame));
    let animation = riff(&animation);
    std::fs::write(&path, &animation).unwrap();
    let error = UserProperties::from_resolved(&resolve()).expect_err("animated WebP must refuse");
    assert!(error.to_string().contains("animated WebP"), "{error}");
    // VP8L's14-bit dimensions declare16384²: reject the decoded/working budget
    // before codec allocation, even though encoded data is a tiny valid fixture.
    let mut huge = valid.clone();
    let vp8l = huge.windows(4).position(|part| part == b"VP8L").unwrap();
    let bits = u32::from_le_bytes(huge[vp8l + 9..vp8l + 13].try_into().unwrap());
    huge[vp8l + 9..vp8l + 13]
        .copy_from_slice(&((bits & 0xf0000000) | 16383 | (16383 << 14)).to_le_bytes());
    let mut over_canvas = [0; 10];
    over_canvas[4..7].copy_from_slice(&[0, 64, 0]);
    over_canvas[7] = 1;
    let mut conflicting = chunk(b"VP8X", &over_canvas);
    conflicting.extend_from_slice(&valid[12..]);
    for bytes in [
        wrong_riff,
        bad_length,
        valid[..valid.len() - 1].to_vec(),
        valid[..12].to_vec(),
        huge,
        riff(&conflicting),
    ] {
        std::fs::write(&path, bytes).unwrap();
        assert!(UserProperties::from_resolved(&resolve()).is_err());
    }
    std::fs::write(&path, &valid).unwrap();
    let properties = UserProperties::from_resolved(&resolve()).unwrap();
    let projected = event(&properties);
    let url = format!(
        "https://wallpaper.invalid{}",
        projected["picture"]["value"].as_str().unwrap()
    );
    let mut assets = WebAssets::open(&fixture.base, "index.html").unwrap();
    assets
        .install_imports(properties.imports().unwrap().mounted().unwrap())
        .unwrap();
    let mut changed = valid.clone();
    let last = changed.len() - 1;
    changed[last] ^= 1;
    std::fs::write(&path, &changed).unwrap();
    assert!(
        crate::assets::tests::buffered_get(&mut assets, &url).is_err(),
        "same-size magic-preserving mutation cannot replace prepared bytes"
    );
}

#[test]
fn gif_winning_origin_http_retains_bytes_frames_delays_and_repeat() {
    use std::time::Duration;
    let fixture = Fixture::new();
    let bytes = Fixture::gif();
    std::fs::write(
        fixture.base.join("same.gif"),
        Fixture::png([0, 255, 0, 255]),
    )
    .unwrap();
    std::fs::write(
        fixture.inner.join("files/same.gif"),
        Fixture::png([0, 255, 0, 255]),
    )
    .unwrap();
    let selected = fixture.outer.join("files/same.gif");
    std::fs::write(&selected, &bytes).unwrap();
    let resolved = fixture.resolve(
        json!({"picture":"files/same.gif"}),
        json!({"picture":"files/same.gif"}),
    );
    let properties = UserProperties::from_resolved(&resolved).unwrap();
    let projected = event(&properties);
    let url = projected["picture"]["value"].as_str().unwrap();
    assert!(url.ends_with(".png"));
    std::fs::rename(&selected, fixture.outer.join("files/retained-gif")).unwrap();
    std::fs::write(&selected, Fixture::png([0, 255, 0, 255])).unwrap();
    let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    server
        .install_imports(properties.imports().unwrap().mounted().unwrap())
        .unwrap();
    let response = get(&mut server, url);
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(
        response
            .windows(25)
            .any(|part| part == b"Content-Type: image/gif\r\n")
    );
    assert_eq!(body(&response), bytes);
    let decoded = wlr_content::decode_raw_image(
        body(&response),
        "GIF HTTP control",
        wlr_content::Limits::default(),
        &mut || Ok(()),
    )
    .unwrap();
    let wlr_content::RawImage::Animated(animation) = decoded else {
        panic!("GIF must retain both frames")
    };
    assert_eq!(animation.extent(), [2, 2]);
    assert_eq!(animation.frame_count(), 2);
    assert_eq!(animation.repeat(), wlr_content::AnimationRepeat::Infinite);
    assert_eq!(animation.cycle_duration(), Duration::from_millis(110));
    assert_eq!(
        animation.frame_at(Duration::from_millis(39)).rgba,
        [255, 0, 0, 255].repeat(4)
    );
    assert_eq!(
        animation.frame_at(Duration::from_millis(40)).rgba,
        [0, 0, 255, 255].repeat(4)
    );
    assert_eq!(
        animation.frame_at(Duration::from_millis(109)).rgba,
        [0, 0, 255, 255].repeat(4)
    );
    assert_eq!(animation.frame_index(Duration::from_millis(110)), 0);
    let collision = fixture.base.join(url.trim_start_matches('/'));
    std::fs::create_dir_all(collision.parent().unwrap()).unwrap();
    std::fs::write(collision, Fixture::png([0, 255, 0, 255])).unwrap();
    assert_eq!(body(&get(&mut server, url)), bytes);
}

#[test]
fn gif_bad_container_working_budget_and_content_mutation_refuse() {
    let fixture = Fixture::new();
    let valid = Fixture::gif();
    let path = fixture.outer.join("files/selected.gif");
    let resolve = || fixture.resolve(json!({}), json!({"picture":"files/selected.gif"}));
    let mut huge = valid.clone();
    huge[6..10].copy_from_slice(&[0, 64, 0, 64]); // 16384² exceeds decoded/scratch budget.
    let mut over_side = valid.clone();
    over_side[6..8].copy_from_slice(&[1, 64]);
    for bytes in [
        b"GIF00a malformed".to_vec(),
        valid[..valid.len() - 1].to_vec(),
        valid[..13].to_vec(),
        huge,
        over_side,
    ] {
        std::fs::write(&path, bytes).unwrap();
        assert!(UserProperties::from_resolved(&resolve()).is_err());
    }
    std::fs::write(&path, &valid).unwrap();
    let properties = UserProperties::from_resolved(&resolve()).unwrap();
    let projected = event(&properties);
    let url = format!(
        "https://wallpaper.invalid{}",
        projected["picture"]["value"].as_str().unwrap()
    );
    let mut assets = WebAssets::open(&fixture.base, "index.html").unwrap();
    assets
        .install_imports(properties.imports().unwrap().mounted().unwrap())
        .unwrap();
    let mut changed = valid.clone();
    changed[11] ^= 1; // Background index: same size and GIF magic, not a new authority.
    std::fs::write(&path, changed).unwrap();
    assert!(crate::assets::tests::buffered_get(&mut assets, &url).is_err());
}

#[test]
fn known_import_suffixes_ignore_case_without_folding_paths() {
    let fixture = Fixture::new();
    let collision = Fixture::png([255, 0, 0, 255]);
    for (name, mime, bytes) in [
        ("Scene.PnG", "image/png", Fixture::png([17, 101, 231, 255])),
        ("Scene.JpEg", "image/jpeg", Fixture::jpeg()),
        ("Scene.WeBp", "image/webp", Fixture::webp()),
        ("Scene.GiF", "image/gif", Fixture::gif()),
    ] {
        let selected = format!("files/{name}");
        std::fs::write(fixture.outer.join(&selected), &bytes).unwrap();
        std::fs::write(
            fixture.outer.join(selected.to_ascii_lowercase()),
            &collision,
        )
        .unwrap();
        std::fs::write(fixture.inner.join(&selected), &collision).unwrap();
        let resolved = fixture.resolve(json!({"picture":selected}), json!({"picture":selected}));
        let properties = UserProperties::from_resolved(&resolved).unwrap();
        let projected = event(&properties);
        let url = projected["picture"]["value"].as_str().unwrap();
        let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
        server
            .install_imports(properties.imports().unwrap().mounted().unwrap())
            .unwrap();
        let response = get(&mut server, url);
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        let split = response
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        let headers = std::str::from_utf8(&response[..split]).unwrap();
        assert!(
            headers
                .lines()
                .any(|line| line == format!("Content-Type: {mime}"))
        );
        assert_eq!(body(&response), bytes, "winning exact-case path {name}");
    }
    for name in ["files/missing.PnG", "files/SCENE.PNG", "files/unknown.XyZ"] {
        if name.ends_with("XyZ") {
            std::fs::write(fixture.outer.join(name), &collision).unwrap();
        }
        let resolved = fixture.resolve(json!({}), json!({"picture":name}));
        assert!(UserProperties::from_resolved(&resolved).is_err(), "{name}");
    }
}
