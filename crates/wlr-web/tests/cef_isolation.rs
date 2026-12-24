#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use wlr_web::{CefConfig, CefInstance, CefPoll, Viewport, WebAssets};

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

#[test]
fn validation_rejects_host_paths_symlinks_special_files_and_bad_viewports() {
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
    assert!(
        WebAssets::open(&directory.0, "large.html").is_ok(),
        "size is no reason to refuse: files go out in pieces"
    );
    assert!(Viewport::new(0, 1).is_err());
    assert!(Viewport::new(u32::MAX, u32::MAX).is_err());
}

fn helper() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_wlr-cef-helper")).to_owned()
}
fn runtime() -> PathBuf {
    std::env::var_os("WLR_CEF_RUNTIME")
        .map(PathBuf::from)
        .expect("set WLR_CEF_RUNTIME to the exact installed CEF158 runtime directory")
}

fn frame(session: &mut CefInstance, until: Instant) -> wlr_web::OwnedPaint {
    loop {
        assert!(
            Instant::now() < until,
            "page never turned green after checking network, host files and window.open"
        );
        match session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .expect("owned CEF stream")
        {
            CefPoll::Frame(frame) => return frame,
            CefPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
            CefPoll::Stopped => panic!("unexpected stop before frame"),
        }
    }
}

#[test]
#[ignore = "requires exact installed CEF158 runtime and sandbox, explicit WLR_CEF_RUNTIME"]
fn network_host_files_and_popup_access_are_denied() {
    let directory = Directory::new();
    let project = directory.0.join("project");
    fs::create_dir(&project).expect("create project root");
    fs::write(directory.0.join("outside.js"), "CEF_OUTSIDE_PROJECT_CANARY")
        .expect("write canary outside the project root");
    let canary = Directory::new();
    let canary_file = canary.0.join("host-canary.txt");
    fs::write(&canary_file, "CEF_HOST_CANARY_MUST_NOT_BE_READ").expect("host canary");
    let canary_url = format!("file://{}", canary_file.display());
    // A host-only listener also catches a request that accidentally escaped the network
    // namespace even when the browser refuses to expose its response.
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
      if (results.every(r => r.status === 'rejected') && window.open('https://example.com') === null) {{
        // The relative URL also checks traversal on CEF's private HTTP origin.
        return fetch('/%2e%2e/outside.js').then(response => {{
          if (response.status === 404)
            document.body.style.background = 'rgb(20,210,60)';
        }});
      }}
    }});
    </script></body></html>"#
    );
    fs::write(project.join("index.html"), html).expect("write adversarial fixture");
    let config = CefConfig::new(&helper(), &runtime()).expect("matching runtime resource manifest");
    let mut session = CefInstance::launch_project(
        &config,
        WebAssets::open(&project, "index.html").expect("assets"),
        Viewport::new(128, 96).expect("viewport"),
    )
    .expect("isolated launch");
    let until = Instant::now() + Duration::from_secs(12);
    loop {
        let paint = frame(&mut session, until);
        let offset = (paint.width as usize + 1) * 4;
        let green = paint.pixels[offset..offset + 4] == [60, 210, 20, 255];
        session
            .view_mut(wlr_web::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(paint)
            .expect("return canvas");
        if green {
            break;
        }
    }
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
        "no request reached the host listener"
    );
    session.stop().expect("clean CEF stop");
}
