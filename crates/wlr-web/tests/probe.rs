use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wlr_web::{BrowserConfig, Viewport, WebAssets, WebError, WebProbe};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock follows epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "wlr-web-test-{}-{stamp}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).expect("create private test root");
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed")
}

#[test]
fn validation_rejects_host_paths_symlinks_special_files_and_size() {
    let directory = Directory::new();
    fs::write(directory.0.join("index.html"), b"<!doctype html>").expect("write HTML");
    assert!(WebAssets::open(&directory.0, "index.html").is_ok());
    for name in [
        "../index.html",
        "/etc/passwd",
        "a//index.html",
        "a/./index.html",
        "index%2ehtml",
        "index.html?x=1",
        "script.js",
        "",
    ] {
        assert!(WebAssets::open(&directory.0, name).is_err(), "entry {name}");
    }
    std::os::unix::fs::symlink("index.html", directory.0.join("link.html"))
        .expect("create symlink");
    assert!(WebAssets::open(&directory.0, "link.html").is_err());
    fs::create_dir(directory.0.join("folder.html")).expect("create directory");
    assert!(WebAssets::open(&directory.0, "folder.html").is_err());
    let root = fs::File::open(&directory.0).expect("open test root");
    rustix::fs::mkfifoat(
        &root,
        "pipe.html",
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .expect("create test FIFO");
    assert!(
        WebAssets::open(&directory.0, "pipe.html").is_err(),
        "FIFO entry must fail without blocking"
    );
    let big = fs::File::create(directory.0.join("large.html")).expect("create sparse file");
    big.set_len(4 * 1024 * 1024 + 1)
        .expect("set sparse file size");
    assert!(WebAssets::open(&directory.0, "large.html").is_err());
    assert!(Viewport::new(0, 1).is_err());
    assert!(Viewport::new(u32::MAX, u32::MAX).is_err());
}

fn config() -> BrowserConfig {
    let executable = std::env::var_os("WLR_WEB_CHROMIUM")
        .expect("set WLR_WEB_CHROMIUM to an installed dedicated Chromium executable");
    BrowserConfig::new(Path::new(&executable)).expect("explicit test browser")
}

fn pixel(frame: &wlr_web::ProbeFrame, x: usize, y: usize) -> &[u8] {
    let offset = (y * frame.width as usize + x) * 4;
    &frame.pixels[offset..offset + 4]
}

#[test]
#[ignore = "requires explicit WLR_WEB_CHROMIUM and working Linux browser sandbox"]
fn actual_html_css_js_frames_resize_stop_and_recovery() {
    let mut probe = WebProbe::launch(
        &config(),
        WebAssets::open(&fixture(), "index.html").expect("fixture assets"),
        Viewport::new(128, 96).expect("viewport"),
    )
    .expect("isolated browser launch");
    let initial = probe
        .capture_after(Duration::ZERO)
        .expect("initial real browser frame");
    assert_eq!(initial.pixels.len(), 128 * 96 * 4);
    assert_eq!(
        pixel(&initial, 1, 1),
        &[220, 30, 40, 255],
        "CSS red background"
    );
    assert_eq!(
        pixel(&initial, 64, 48),
        &[10, 60, 230, 255],
        "CSS blue marker"
    );
    let animated = probe
        .capture_after(Duration::from_millis(1250))
        .expect("timed JS frame");
    assert_eq!(
        pixel(&animated, 1, 1),
        &[20, 210, 60, 255],
        "JS timer changed background"
    );
    assert_eq!(
        pixel(&animated, 8, 48),
        &[10, 60, 230, 255],
        "JS moved marker"
    );
    assert!(animated.timestamp >= Duration::from_millis(1250));
    probe
        .resize(Viewport::new(160, 90).expect("new viewport"))
        .expect("resize");
    let resized = probe
        .capture_after(Duration::ZERO)
        .expect("resized screenshot");
    assert_eq!((resized.width, resized.height), (160, 90));
    assert_eq!(pixel(&resized, 1, 1), &[20, 210, 60, 255]);
    probe.stop().expect("stop and reap");
    probe.stop().expect("idempotent stop");
    assert!(matches!(
        probe.capture_after(Duration::ZERO),
        Err(WebError::Stopped)
    ));
    let mut recovered = WebProbe::launch(
        &config(),
        WebAssets::open(&fixture(), "index.html").expect("fresh assets"),
        Viewport::new(32, 24).expect("viewport"),
    )
    .expect("fresh browser session");
    assert_eq!(
        pixel(
            &recovered
                .capture_after(Duration::ZERO)
                .expect("recovered frame"),
            1,
            1
        ),
        &[220, 30, 40, 255]
    );
}

#[test]
#[ignore = "requires explicit WLR_WEB_CHROMIUM and working Linux browser sandbox"]
fn network_host_files_and_popup_access_are_denied() {
    let directory = Directory::new();
    let canary = Directory::new();
    let canary_file = canary.0.join("host-canary.txt");
    fs::write(&canary_file, "WEB_PROBE_HOST_CANARY_MUST_NOT_BE_READ").expect("host canary");
    let canary_url = format!("file://{}", canary_file.display());
    // A host-only listener also catches a request that accidentally escaped the network
    // namespace, independently of the screenshot result. CSP is defense in depth.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("host-only listener");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let port = listener.local_addr().expect("listener address").port();
    let html = format!(
        r#"<!doctype html><html><body style="margin:0;background:rgb(220,30,40)"><script>
    Promise.allSettled([
      fetch('{canary_url}'),
      fetch('https://example.com/'),
      fetch('http://127.0.0.1:{port}/'),
      fetch('https://wallpaper.invalid/%2e%2e/outside.txt')
    ]).then(results => {{
      if (results.every(r => r.status === 'rejected') && window.open('https://example.com') === null)
        document.body.style.background = 'rgb(20,210,60)';
    }});
    </script></body></html>"#
    );
    fs::write(directory.0.join("index.html"), html).expect("write adversarial fixture");
    let mut probe = WebProbe::launch(
        &config(),
        WebAssets::open(&directory.0, "index.html").expect("assets"),
        Viewport::new(32, 24).expect("viewport"),
    )
    .expect("isolated launch");
    let frame = probe
        .capture_after(Duration::from_millis(10))
        .expect("denied request frame");
    assert_eq!(
        pixel(&frame, 1, 1),
        &[20, 210, 60, 255],
        "all denied requests and popup were observable in browser JS"
    );
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "no request reached the host listener"
    );
}

#[test]
#[ignore = "requires explicit WLR_WEB_CHROMIUM and working Linux browser sandbox"]
fn endless_javascript_has_deadline_and_next_session_recovers() {
    let directory = Directory::new();
    fs::write(
        directory.0.join("index.html"),
        "<!doctype html><script>for (;;) {}</script>",
    )
    .expect("write endless JS");
    let started = Instant::now();
    let bounded = config()
        .with_timeout(Duration::from_secs(3))
        .expect("bounded config");
    let error = WebProbe::launch(
        &bounded,
        WebAssets::open(&directory.0, "index.html").expect("assets"),
        Viewport::new(32, 24).expect("viewport"),
    )
    .expect_err("infinite JS must not load successfully");
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "deadline plus cleanup: {}",
        started.elapsed().as_secs_f64()
    );
    assert!(
        error.to_string().contains("deadline")
            || error.to_string().contains("closed CDP")
            || error.to_string().contains("exited"),
        "explicit failure: {error}"
    );
    let mut recovered = WebProbe::launch(
        &config(),
        WebAssets::open(&fixture(), "index.html").expect("fresh assets"),
        Viewport::new(32, 24).expect("viewport"),
    )
    .expect("recovery after hung script");
    recovered
        .capture_after(Duration::ZERO)
        .expect("frame after recovery");
}
